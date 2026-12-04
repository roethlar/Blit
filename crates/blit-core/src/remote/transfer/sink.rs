//! Pluggable write backends for the transfer pipeline.
//!
//! Every src→dst combination flows through `TransferSource → plan → prepare → TransferSink`.
//! Implementations handle the actual write: local filesystem, TCP data plane, etc.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use eyre::{Context, Result};

use crate::buffer::BufferSizer;
use crate::checksum::ChecksumType;

use crate::entry_name::{EntryName, Named};
use crate::generated::{ComparisonMode, FileHeader};
use crate::remote::transfer::payload::PreparedPayload;
use crate::remote::transfer::progress::{ByteProgressSink, NoProbe, Probe};
use crate::remote::transfer::small_file_probe::{BoundSmallFileProbe, MemberTimingReport};
use crate::remote::transfer::source::TransferSource;

// Re-export for consumers.
pub use super::data_plane::DataPlaneSession;
use super::data_plane::FileSendOutcome;

/// Upper bound on the per-file failures one outcome reports.
/// [`SinkOutcome::files_failed_total`] keeps counting past it, so a
/// catastrophic run still carries an exact count behind a bounded list —
/// the same list the summary and the wire carry. The wire list is
/// bounded by encoded bytes as well
/// ([`MAX_WIRE_FAILURES_ENCODED_BYTES`]), so it can be shorter than this
/// count when the entries are long.
pub const MAX_REPORTED_FILE_FAILURES: usize = 64;

/// Ceiling on one reported failure's `reason`, in bytes (cr-pfc4-2).
/// A reason is a formatted `eyre` chain, whose length is bounded by
/// nothing — a deep `with_context` stack over a long path grows it
/// without limit. The report's job is to say WHY a file failed, and the
/// head of that chain is what says it, so the head is what survives the
/// bound.
pub(crate) const MAX_FAILURE_REASON_BYTES: usize = 1024;

/// Ceiling on one reported failure's `relative_path`, in bytes
/// (cr-pfc4-2). Deliberately generous: the path is the report's
/// identity half, so it is carried WHOLE for anything a real filesystem
/// holds — 4 KiB clears every practical manifest path, including a
/// Windows extended-length one. Past it the TAIL survives, because the
/// tail is what names the file.
pub const MAX_FAILURE_PATH_BYTES: usize = 4 * 1024;

/// Aggregate budget for one summary's encoded `failures` list, in bytes
/// (cr-pfc4-2).
///
/// [`MAX_REPORTED_FILE_FAILURES`] bounds how many entries the report
/// carries, not how many bytes they encode to — 64 near-maximum
/// path+reason strings encode to megabytes. The report rides the closing
/// `Summary` frame, which is ONE protobuf frame under tonic's default
/// 4 MiB decode limit, so an oversized report does not degrade the
/// report: the peer rejects the whole frame, and a session that
/// successfully contained its per-file failures faults at the very end
/// and delivers no summary at all.
///
/// Same frame discipline, and the same deliberately conservative
/// posture, as the in-stream carrier's `MAX_IN_STREAM_TAR_HEADER_BYTES`
/// (D-2026-07-10-1): bound the sender's encoded bytes far below the
/// limit instead of trusting the shape to stay small. 256 KiB leaves
/// the summary's other fields, the frame envelope, and any future field
/// more than an order of magnitude of headroom.
pub const MAX_WIRE_FAILURES_ENCODED_BYTES: usize = 256 * 1024;

/// ssc-6: ceiling on the encoded exact failed-path set a summary carries
/// for retry passes (1 MiB ≈ 16k paths of 64 bytes). Past it the set is
/// marked truncated and the initiator retries only the named report.
pub const MAX_WIRE_FAILED_PATHS_ENCODED_BYTES: usize = 1024 * 1024;

/// cr-rework-1: ceiling on the encoded exact set of failed paths that
/// left this run's own incomplete copy at the destination
/// ([`INCOMPLETE_LEFT_IN_PLACE`]). A subset of the failed-path set; 256 KiB
/// keeps the summary frame far below tonic's 4 MiB limit beside the other
/// two budgets. Past it the set is marked truncated.
pub const MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES: usize = 256 * 1024;

/// Encoded overhead one `failures` entry costs its parent message: the
/// repeated field's tag plus its length delimiter. Field 7 of
/// `TransferSummary` tags in one byte and a per-entry-bounded entry's
/// length varint fits in two, so 8 is deliberately conservative — the
/// same "count the envelope, then round up" posture as
/// `transfer_session`'s `in_stream_tar_header_cost`.
const WIRE_FAILURE_ENVELOPE_BYTES: usize = 8;

/// One per-entry-bounded failure must always fit the aggregate budget.
/// A report that carries a non-zero count has to carry at least one
/// name: "10 files failed" with an empty list tells an operator nothing
/// to act on. Held here as a compile-time property of the constants
/// rather than a runtime special case in [`SinkOutcome::wire_failures`].
const _: () = assert!(
    MAX_FAILURE_PATH_BYTES + MAX_FAILURE_REASON_BYTES + 2 * WIRE_FAILURE_ENVELOPE_BYTES
        <= MAX_WIRE_FAILURES_ENCODED_BYTES,
    "one bounded failure entry must always fit the aggregate byte budget"
);

/// Marker a bounded report string carries so a reader can tell a
/// truncated string from a short one. ASCII on purpose: it is counted
/// against a BYTE budget, so its own length must not depend on the text
/// around it.
const TRUNCATION_MARKER: &str = "[truncated]";

/// Largest char boundary at or below `index`.
///
/// `str::floor_char_boundary` is still unstable, and this cannot be a
/// plain byte slice: slicing mid-character panics, and a byte-sliced
/// multibyte edge is not valid UTF-8 — exactly what a protobuf `string`
/// field may not carry.
fn floor_char_boundary(value: &str, index: usize) -> usize {
    if index >= value.len() {
        return value.len();
    }
    let mut at = index;
    while at > 0 && !value.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Smallest char boundary at or above `index` — the tail-preserving
/// counterpart. Rounding UP only ever shortens the kept tail, so it can
/// never break the byte bound it is computed against.
fn ceil_char_boundary(value: &str, index: usize) -> usize {
    if index >= value.len() {
        return value.len();
    }
    let mut at = index;
    while at < value.len() && !value.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// `value` bounded to `max_bytes`, keeping its HEAD and marking the cut.
/// A value already inside the bound is copied byte-identically, so
/// ordinary reports pass through untouched. The result never exceeds
/// `max_bytes`: a bound too small for [`TRUNCATION_MARKER`] keeps
/// content over annotation rather than overshoot (unreachable for the
/// constants above, but the bound is honored unconditionally).
fn bounded_head(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    if max_bytes <= TRUNCATION_MARKER.len() {
        return value[..floor_char_boundary(value, max_bytes)].to_string();
    }
    let end = floor_char_boundary(value, max_bytes - TRUNCATION_MARKER.len());
    let mut bounded = String::with_capacity(end + TRUNCATION_MARKER.len());
    bounded.push_str(&value[..end]);
    bounded.push_str(TRUNCATION_MARKER);
    bounded
}

/// `value` bounded to `max_bytes`, keeping its TAIL and marking the cut.
/// Same byte guarantee and same byte-identical passthrough as
/// [`bounded_head`]; used for the path, whose tail is the filename.
fn bounded_tail(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    if max_bytes <= TRUNCATION_MARKER.len() {
        let start = ceil_char_boundary(value, value.len() - max_bytes);
        return value[start..].to_string();
    }
    let keep = max_bytes - TRUNCATION_MARKER.len();
    let start = ceil_char_boundary(value, value.len() - keep);
    let mut bounded = String::with_capacity(TRUNCATION_MARKER.len() + value.len() - start);
    bounded.push_str(TRUNCATION_MARKER);
    bounded.push_str(&value[start..]);
    bounded
}

/// One file the destination could not materialize, named for the
/// end-of-operation summary. `relative_path` is the manifest-relative
/// wire path, empty for the single-file destination convention (the
/// destination root IS the file — same rule as `FileHeader`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileFailure {
    pub relative_path: String,
    pub reason: String,
    /// The failed entry's exact name bytes when they are not the text's —
    /// set where the failure is made, so a name that collides with another
    /// in its lossy text still names its own file (review cr-jl3afix1-1).
    pub raw_relative_path: Option<Vec<u8>>,
    /// D-2026-11-24-1: the failure left this run's own incomplete copy at
    /// the destination — set where that is known, never read from
    /// `reason`, which is for people.
    pub left_in_place: bool,
    /// cr-ecm36-3: `relative_path` is the report's shortened rendering of a
    /// longer name — for people only; the exact name is in the failed-path
    /// set. Read back from a peer's report; never set where a failure is
    /// made.
    pub path_shortened: bool,
    /// cr-ecm37-3: whether the failure left this run's copy is not known —
    /// the destination could not be looked at. `left_in_place` is false
    /// then.
    pub left_unknown: bool,
    /// cr-r49-1: the entry is one the source's scan could not read — a
    /// directory it could not list — and its retry reads what stands there
    /// again by the run's own rules. Set where the scan knows it, never read
    /// from `reason`.
    pub unread: bool,
    /// TRANSFER_RULINGS T2 (D-2026-11-24-1): not copied because the
    /// destination file this name leads to is one the run vouched for under
    /// this other name — the failure's kind, carried, never read from
    /// `reason`.
    pub same_file_as: Option<crate::claims::EntryName>,
    /// TREE_FIDELITY D1, D7 (slice 3): what the failed entry is — a
    /// directory that could not be made, or at whose name something else
    /// stands — carried, never read from `reason`. Slice 5: or a link.
    pub entry_kind: crate::generated::ManifestEntryKind,
    /// TREE_FIDELITY D5, D12 (slice 5): a link's entry not made for a reason
    /// of the link's own — the system, the filesystem, its target's family —
    /// carried, never read from `reason`; `None` for every other failure.
    pub link_failure: crate::generated::LinkFailure,
}

impl FileFailure {
    /// The exact name of the entry that failed.
    pub fn name(&self) -> EntryName {
        EntryName::of(&self.relative_path, self.raw_relative_path.as_deref())
    }

    /// Wire form of one contained failure (contract v6), per-entry
    /// bounded (cr-pfc4-2).
    ///
    /// The per-string bounds live HERE, not at the call site, so no
    /// producer of a wire entry can put an unbounded string on the
    /// closing summary frame: `reason` keeps its head up to
    /// [`MAX_FAILURE_REASON_BYTES`], `relative_path` keeps its tail up
    /// to [`MAX_FAILURE_PATH_BYTES`]. Both cut on a char boundary and
    /// mark the cut; anything already inside its bound is copied
    /// byte-identically. The in-memory record keeps its full strings —
    /// the bound is the wire's, and the whole reason is already in the
    /// log `record_failure` wrote.
    pub fn to_wire(&self) -> crate::generated::FileFailure {
        let relative_path = bounded_tail(&self.relative_path, MAX_FAILURE_PATH_BYTES);
        crate::generated::FileFailure {
            // cr-ecm36-3: said, when the path was shortened.
            path_shortened: self.path_shortened || relative_path != self.relative_path,
            relative_path,
            reason: bounded_head(&self.reason, MAX_FAILURE_REASON_BYTES),
            // A cut name is no identity: bytes past the bound are dropped
            // whole, and the text stands alone.
            raw_relative_path: self
                .raw_relative_path
                .clone()
                .filter(|raw| raw.len() <= MAX_FAILURE_PATH_BYTES)
                .unwrap_or_default(),
            left_in_place: self.left_in_place,
            left_unknown: self.left_unknown,
            failed_path_at: 0,
            unread: self.unread,
            same_file: self.same_file_as.is_some(),
            same_file_as: self
                .same_file_as
                .as_ref()
                .map(|other| other.text.clone())
                .unwrap_or_default(),
            same_file_as_raw: self
                .same_file_as
                .as_ref()
                .and_then(|other| other.raw.clone())
                .unwrap_or_default(),
            entry_kind: self.entry_kind as i32,
            link_failure: self.link_failure as i32,
        }
    }

    /// The inverse, for a caller reading a peer's summary back into the
    /// in-memory report (the local summary surface, pfc-5's renderer).
    pub fn from_wire(wire: &crate::generated::FileFailure) -> Self {
        Self {
            relative_path: wire.relative_path.clone(),
            reason: wire.reason.clone(),
            raw_relative_path: (!wire.raw_relative_path.is_empty())
                .then(|| wire.raw_relative_path.clone()),
            // cr-ecm34-5: as the wire carries it (contract 30).
            left_in_place: wire.left_in_place,
            path_shortened: wire.path_shortened,
            // cr-ecm37-3: as the wire carries it (contract 32).
            left_unknown: wire.left_unknown,
            // cr-r49-1: as the wire carries it.
            unread: wire.unread,
            // TRANSFER_RULINGS T2: as the wire carries it (contract 36).
            same_file_as: wire.same_file.then(|| crate::claims::EntryName {
                text: wire.same_file_as.clone(),
                raw: (!wire.same_file_as_raw.is_empty()).then(|| wire.same_file_as_raw.clone()),
            }),
            // TREE_FIDELITY D1: as the wire carries it (contract 39); a kind
            // this build does not know reads as a file's.
            entry_kind: crate::generated::ManifestEntryKind::try_from(wire.entry_kind)
                .unwrap_or_default(),
            // TREE_FIDELITY D5 (slice 5): as the wire carries it (contract
            // 41); a kind this build does not know reads as none of its own.
            link_failure: crate::generated::LinkFailure::try_from(wire.link_failure)
                .unwrap_or_default(),
        }
    }
}

/// cr-ecm37-5: each failure's place in a summary's failed-path list `paths`
/// (with `raw` at their places, or none) — 1-based, 0 where the list does
/// not carry it — by its exact identity.
fn report_links<'a>(paths: &'a [String], raw: &'a [Vec<u8>]) -> impl Fn(&FileFailure) -> u32 + 'a {
    let mut places: std::collections::HashMap<(&'a str, &'a [u8]), u32> =
        std::collections::HashMap::with_capacity(paths.len());
    for (at, path) in paths.iter().enumerate() {
        let bytes = raw.get(at).map_or(&[][..], Vec::as_slice);
        places
            .entry((path.as_str(), bytes))
            .or_insert(u32::try_from(at).map_or(0, |at| at.saturating_add(1)));
    }
    move |failure: &FileFailure| {
        // cr-ecm38-6: a path already shortened is a rendering, no identity:
        // it takes no link, even where another file bears it as its name.
        if failure.path_shortened {
            return 0;
        }
        let bytes = failure.raw_relative_path.as_deref().unwrap_or_default();
        places
            .get(&(failure.relative_path.as_str(), bytes))
            .copied()
            .unwrap_or(0)
    }
}

/// cr-ecm37-5: an in-memory report as it goes back on the wire, each entry
/// linked to its exact name's place in `paths` — whole, as a summary that
/// stays in this process holds it.
pub fn failures_to_report(
    failures: &[FileFailure],
    paths: &[String],
    raw: &[Vec<u8>],
) -> Vec<crate::generated::FileFailure> {
    let place_of = report_links(paths, raw);
    failures
        .iter()
        .map(|failure| {
            let mut entry = failure.to_wire();
            entry.failed_path_at = place_of(failure);
            entry
        })
        .collect()
}

/// cr-ecm37-5: a report read back from a summary whose failed-path list is
/// `paths` (with `raw` at their places, or none): each entry linked to its
/// exact name there is that name again — its path no longer shortened.
pub fn failures_from_report(
    wire: &[crate::generated::FileFailure],
    paths: &[String],
    raw: &[Vec<u8>],
) -> Vec<FileFailure> {
    wire.iter()
        .map(|entry| {
            let mut failure = FileFailure::from_wire(entry);
            let at = (entry.failed_path_at as usize).checked_sub(1);
            if let Some((at, path)) = at.and_then(|at| paths.get(at).map(|path| (at, path))) {
                failure.relative_path = path.clone();
                failure.raw_relative_path = raw.get(at).filter(|bytes| !bytes.is_empty()).cloned();
                failure.path_shortened = false;
            }
            failure
        })
        .collect()
}

/// TRANSFER_RULINGS T2: ceiling on the encoded clash list one summary
/// carries ([`SinkOutcome::wire_clashes`]) — past the 64 failures the report
/// samples, every clash it can fit; past it the list says it is cut short and
/// `files_failed` stays exact. Beside the summary's other budgets, below
/// tonic's 4 MiB frame by at least half a MiB with every list full
/// (`delegated_summary`'s
/// `a_summary_with_every_list_full_fits_its_frame_with_room_to_spare`): it
/// was 512 KiB, which left less than 300 KiB.
pub const MAX_WIRE_CLASHES_ENCODED_BYTES: usize = 384 * 1024;

/// What one entry of a summary's list of messages costs the frame, exactly:
/// its field's tag (two bytes for a field numbered 16 or more, which every
/// list this is used for is), its length and itself.
fn listed_entry_cost(len: usize) -> usize {
    2usize
        .saturating_add(prost::encoding::encoded_len_varint(len as u64))
        .saturating_add(len)
}

/// TRANSFER_RULINGS T2: clashes in wire form, in the order they were met,
/// bounded by [`MAX_WIRE_CLASHES_ENCODED_BYTES`] — `(clashes, truncated)`.
/// A name longer than a report's path bound travels as its text alone.
pub fn clashes_to_wire(
    clashes: &[crate::claims::SameFile],
) -> (Vec<crate::generated::FileClash>, bool) {
    use prost::Message as _;
    let mut out = Vec::new();
    let mut remaining = MAX_WIRE_CLASHES_ENCODED_BYTES;
    for clash in clashes {
        let raw = |name: &crate::claims::EntryName| {
            name.raw
                .clone()
                .filter(|raw| raw.len() <= MAX_FAILURE_PATH_BYTES)
                .unwrap_or_default()
        };
        let entry = crate::generated::FileClash {
            relative_path: clash.name.text.clone(),
            raw_relative_path: raw(&clash.name),
            same_file_as: clash.other.text.clone(),
            same_file_as_raw: raw(&clash.other),
        };
        let cost = listed_entry_cost(entry.encoded_len());
        let Some(left) = remaining.checked_sub(cost) else {
            return (out, true);
        };
        remaining = left;
        out.push(entry);
    }
    (out, false)
}

/// TRANSFER_RULINGS T2 (a later retry): ceiling on the encoded list of
/// failed entries' places one summary carries
/// (`TransferSummary.failed_paths_place`). Past it the list stops, and the
/// places it does not reach are not known — which a later retry reads as
/// "write nothing that stands there". Beside the summary's other budgets,
/// below tonic's 4 MiB frame by at least half a MiB with every list full
/// (see [`MAX_WIRE_CLASHES_ENCODED_BYTES`]); each entry counted at its exact
/// cost, about 25 bytes for a file of its own, so some 5,000 places fit.
pub const MAX_WIRE_PLACES_ENCODED_BYTES: usize = 128 * 1024;

/// TRANSFER_RULINGS T2 (a later retry): failed entries' places in wire form,
/// at their places, bounded by [`MAX_WIRE_PLACES_ENCODED_BYTES`]. A name
/// longer than a report's path bound travels as its text alone; a list of
/// places none of which is known is no list at all.
pub fn places_to_wire(
    places: &[Option<crate::claims::Place>],
) -> Vec<crate::generated::FailedPlace> {
    use prost::Message as _;
    if places.iter().all(Option::is_none) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(places.len());
    let mut remaining = MAX_WIRE_PLACES_ENCODED_BYTES;
    for place in places {
        let mut entry = crate::claims::place_to_wire(place.as_ref());
        if entry.other_name_raw.len() > MAX_FAILURE_PATH_BYTES {
            entry.other_name_raw.clear();
        }
        let cost = listed_entry_cost(entry.encoded_len());
        let Some(left) = remaining.checked_sub(cost) else {
            break;
        };
        remaining = left;
        out.push(entry);
    }
    out
}

/// The inverse of [`clashes_to_wire`], for a summary read back.
pub fn clashes_from_wire(wire: &[crate::generated::FileClash]) -> Vec<crate::claims::SameFile> {
    let name = |text: &str, raw: &[u8]| crate::claims::EntryName {
        text: text.to_string(),
        raw: (!raw.is_empty()).then(|| raw.to_vec()),
    };
    wire.iter()
        .map(|entry| crate::claims::SameFile {
            name: name(&entry.relative_path, &entry.raw_relative_path),
            other: name(&entry.same_file_as, &entry.same_file_as_raw),
        })
        .collect()
}

/// A set of names in wire form, each by its text: sorted, bounded by
/// `budget` encoded bytes, `(paths, truncated)`.
fn wire_text_set<'a>(
    names: impl Iterator<Item = &'a EntryName>,
    budget: usize,
) -> (Vec<String>, bool) {
    let mut paths: Vec<&String> = names.map(|name| &name.text).collect();
    paths.sort();
    let mut out = Vec::new();
    let mut remaining = budget;
    for path in paths {
        let cost = path.len().saturating_add(4);
        if cost > remaining {
            return (out, true);
        }
        remaining -= cost;
        out.push(path.clone());
    }
    (out, false)
}

/// A set of names in wire form, each by its exact bytes: sorted, bounded
/// like [`wire_text_set`], `(entries, truncated)`.
fn wire_raw_set<'a>(names: impl Iterator<Item = &'a [u8]>, budget: usize) -> (Vec<Vec<u8>>, bool) {
    let mut entries: Vec<&[u8]> = names.collect();
    entries.sort();
    let mut out = Vec::new();
    let mut remaining = budget;
    for entry in entries {
        let cost = entry.len().saturating_add(4);
        if cost > remaining {
            return (out, true);
        }
        remaining -= cost;
        out.push(entry.to_vec());
    }
    (out, false)
}

/// A set of names in its two wire lists: those that are text by their text,
/// those that are not by their bytes (cr-jl4fix2-1's form), and whether
/// either list was cut short. `shared`: the two lists share one budget of
/// [`MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES`] (the removed-incomplete lists,
/// whose bytes list is new in contract 38 and must not grow the summary);
/// otherwise each has its own (the left-in-place lists, as they were).
fn wire_name_lists(
    names: &std::collections::HashSet<EntryName>,
    shared: bool,
) -> (Vec<String>, Vec<Vec<u8>>, bool) {
    let (text, text_truncated) = wire_text_set(
        names.iter().filter(|name| name.raw.is_none()),
        MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES,
    );
    let left = if shared {
        let spent: usize = text.iter().map(|path| path.len().saturating_add(4)).sum();
        MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES.saturating_sub(spent)
    } else {
        MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES
    };
    let (raw, raw_truncated) = wire_raw_set(names.iter().filter_map(EntryName::raw), left);
    (text, raw, text_truncated || raw_truncated)
}

/// Outcome of writing payload(s) to a sink.
///
/// manifest-key-display-text (D-2026-11-24-1): every entry in it is known by
/// its exact name ([`EntryName`]) — its text, and its bytes where its name is
/// not text — as every write site gives it: two names that show as one text
/// fail, are left in place, are removed and are retried as two entries.
#[derive(Debug, Default, Clone)]
pub struct SinkOutcome {
    pub files_written: usize,
    pub bytes_written: u64,
    /// Files that failed on their own while the session continued
    /// (D-2026-07-30-1), capped at [`MAX_REPORTED_FILE_FAILURES`].
    pub failures: Vec<FileFailure>,
    /// Every per-file failure counted, including those past the cap.
    pub files_failed_total: u64,
    /// Exact identity of every entry this outcome failed, uncapped and
    /// separate from the reported list (pfc-3, cr-ssc1-1): one payload's
    /// is bounded by the payload (a shard holds at most 4096 members), a
    /// merged outcome's is the session's exact failed set — what the
    /// mirror's shield, the retry set and [`SinkOutcome::file_failed`]
    /// answer from. A total past it ([`SinkOutcome::has_unnamed_failures`])
    /// is a count of failures no name was given for.
    failed: std::collections::HashSet<EntryName>,
    /// cr-rework-1: the exact subset of `failed` whose failure left this
    /// run's own incomplete copy at the destination — recorded here, at the
    /// one point every failure passes through, from the failure's own flag
    /// (D-2026-11-24-1: never from its words).
    left_in_place: std::collections::HashSet<EntryName>,
    /// cr-rework-3: the failed entries whose incomplete copy this outcome's
    /// writes positively removed. The retry loop keeps an entry classified
    /// as this run's leftover only while the copy is still there; once a
    /// retry removed it, a file that appears at the name later is protected
    /// by `--ignore-existing` like any other.
    removed_incomplete: std::collections::HashSet<EntryName>,
    /// cr-ecm37-3: the failed entries whose failure may or may not have left
    /// this run's copy — the destination could not be looked at — and how
    /// many failures said so, for the account to tell whether its report
    /// carried them all.
    left_unknown: std::collections::HashSet<EntryName>,
    left_unknown_total: u64,
    /// cr-r49-1: the failed entries that are one the source's scan could not
    /// read ([`FileFailure::unread`]) — exact, uncapped, merged like
    /// `failed`, so the retry set says it of each.
    unread: std::collections::HashSet<EntryName>,
    /// TREE_FIDELITY D7 (slice 3): the failed entries that are a
    /// DIRECTORY's ([`FileFailure::entry_kind`]) — slice 5: or a LINK's — by
    /// their kind, exact, uncapped, merged like `failed`, so the retry set
    /// says it of each, past the report's sample; a file's is none of them.
    /// Boxed, and none until one fails: an outcome is made for every write,
    /// and is held in the session's futures (tests/stack_budget.rs).
    // Boxed for its size, not its contents: 8 bytes beside a map's 48, in
    // every outcome — the 48 cost the session ~3 KiB of stack (measured).
    #[allow(clippy::box_collection)]
    kinds: Option<Box<std::collections::HashMap<EntryName, crate::generated::ManifestEntryKind>>>,
    /// TRANSFER_RULINGS T2: every clash recorded, uncapped — the summary
    /// carries them all, past the 64 failures it samples.
    clashes: Vec<crate::claims::SameFile>,
}

impl SinkOutcome {
    /// A clean write of `files_written` file(s) carrying `bytes_written`
    /// bytes. Write sites construct through this rather than a struct
    /// literal so later fields do not ripple through every one of them.
    pub fn written(files_written: usize, bytes_written: u64) -> Self {
        Self {
            files_written,
            bytes_written,
            ..Self::default()
        }
    }

    /// cr-rework-3: name `name` among the failures whose incomplete copy was
    /// removed.
    pub fn mark_removed_incomplete(&mut self, name: impl Into<EntryName>) {
        self.removed_incomplete.insert(name.into());
    }

    /// cr-rework-3: the failed entries whose incomplete copy was removed.
    pub fn removed_incomplete(&self) -> &std::collections::HashSet<EntryName> {
        &self.removed_incomplete
    }

    /// Whether `name`'s failure left this run's incomplete copy in place,
    /// by the exact set (D-2026-11-24-1).
    pub fn left_in_place_holds(&self, name: &(impl Named + ?Sized)) -> bool {
        self.left_in_place.contains(name.exact_name())
    }

    /// cr-ecm37-3: whether `name`'s failure may or may not have left this
    /// run's copy — the destination could not be looked at.
    pub fn left_unknown_holds(&self, name: &(impl Named + ?Sized)) -> bool {
        self.left_unknown.contains(name.exact_name())
    }

    /// One file that could not be written. Nothing is counted as landed
    /// for it — a failed file is never a written file, whatever partial
    /// bytes reached the destination.
    pub fn failed(name: impl Into<EntryName>, reason: impl Into<String>) -> Self {
        Self::failed_leaving(name, reason, false)
    }

    /// [`failed`](Self::failed), saying whether the failure left this run's
    /// incomplete copy at the destination (D-2026-11-24-1).
    pub fn failed_leaving(
        name: impl Into<EntryName>,
        reason: impl Into<String>,
        left_in_place: bool,
    ) -> Self {
        let mut outcome = Self::default();
        outcome.record_failure_as(
            name.into(),
            reason.into(),
            Some(left_in_place),
            false,
            crate::generated::ManifestEntryKind::File,
        );
        outcome
    }

    /// cr-ecm37-3: [`failed`](Self::failed), saying that whether the failure
    /// left this run's copy is not known — the destination could not be
    /// looked at.
    pub fn failed_unknown(name: impl Into<EntryName>, reason: impl Into<String>) -> Self {
        let mut outcome = Self::default();
        outcome.record_failure_as(
            name.into(),
            reason.into(),
            None,
            false,
            crate::generated::ManifestEntryKind::File,
        );
        outcome
    }

    /// Record one per-file failure that left nothing of this run's behind.
    /// The reported list stops growing at [`MAX_REPORTED_FILE_FAILURES`];
    /// the total keeps counting.
    pub fn record_failure(&mut self, name: impl Into<EntryName>, reason: impl Into<String>) {
        self.record_failure_as(
            name.into(),
            reason.into(),
            Some(false),
            false,
            crate::generated::ManifestEntryKind::File,
        );
    }

    /// cr-ecm38-1: record a failure of the entry named `relative_path` with
    /// the bytes `raw_relative_path` where its name is not text.
    pub fn record_known_failure(
        &mut self,
        relative_path: impl Into<String>,
        raw_relative_path: Option<Vec<u8>>,
        reason: impl Into<String>,
    ) {
        self.record_scan_failure(relative_path, raw_relative_path, reason, false);
    }

    /// cr-r49-1: [`record_known_failure`](Self::record_known_failure) for a
    /// failure a source's scan reported, saying whether the entry is one
    /// the scan could not read (`unread`) — the retry set says it of the
    /// entry, exactly.
    pub fn record_scan_failure(
        &mut self,
        relative_path: impl Into<String>,
        raw_relative_path: Option<Vec<u8>>,
        reason: impl Into<String>,
        unread: bool,
    ) {
        self.record_failure_as(
            EntryName::owned(relative_path.into(), raw_relative_path),
            reason.into(),
            Some(false),
            unread,
            crate::generated::ManifestEntryKind::File,
        );
    }

    /// [`record_failure`](Self::record_failure) for an entry whose exact
    /// name bytes are not its text's (review cr-jl3afix1-1).
    pub fn record_named_failure(
        &mut self,
        relative_path: impl Into<String>,
        raw_relative_path: Option<Vec<u8>>,
        reason: impl Into<String>,
    ) {
        self.record_failure_leaving(relative_path, raw_relative_path, reason, false);
    }

    /// Record one per-file failure, saying whether it left this run's own
    /// incomplete copy at the destination. D-2026-11-24-1: that is said
    /// here, as a flag, by whoever knows it — never read from `reason`.
    pub fn record_failure_leaving(
        &mut self,
        relative_path: impl Into<String>,
        raw_relative_path: Option<Vec<u8>>,
        reason: impl Into<String>,
        left_in_place: bool,
    ) {
        self.record_failure_as(
            EntryName::owned(relative_path.into(), raw_relative_path),
            reason.into(),
            Some(left_in_place),
            false,
            crate::generated::ManifestEntryKind::File,
        );
    }

    /// Record one per-file failure of the entry `name` with its disposition:
    /// `Some(true)` it left this run's copy, `Some(false)` it left nothing,
    /// `None` (cr-ecm37-3) that is not known — and (cr-r49-1) whether it is
    /// an entry the source's scan could not read, and (TREE_FIDELITY slice
    /// 4, `tf-4d`) what the entry is, `kind`: said as what it is, and carried
    /// with the failure.
    fn record_failure_as(
        &mut self,
        name: EntryName,
        reason: String,
        left: Option<bool>,
        unread: bool,
        kind: crate::generated::ManifestEntryKind,
    ) {
        if unread {
            self.unread.insert(name.clone());
        }
        let left_in_place = left == Some(true);
        if left.is_none() {
            self.left_unknown.insert(name.clone());
            self.left_unknown_total = self.left_unknown_total.saturating_add(1);
        }
        // Every contained failure is logged here, exactly once — the one
        // point every recorded failure passes through. A contained file
        // that logs nothing is indistinguishable from a transferred one,
        // and the log is the only surface a failure has until the summary
        // carries the report. `merge`/`merge_failures` copy records rather
        // than re-recording them, so no file is logged twice.
        // names-raw-on-terminal: said for people, so the name is shown as
        // every message shows one — by the exact bytes it was recorded
        // with, where it is not text (manifest-key-display-text: every
        // write site records a failure by the exact name it holds).
        let named = if name.text.is_empty() {
            "<destination root>".to_string()
        } else {
            crate::shown::name(&name.text, name.raw.as_deref())
        };
        // tf-4d: by what the entry is, from its kind — never a directory
        // (slice 5: nor a link) said as a file.
        let what = crate::entry_kind::said(kind);
        log::warn!(
            "{what} failed, session continues: {named} ({})",
            crate::shown::text(&reason)
        );
        self.files_failed_total = self.files_failed_total.saturating_add(1);
        if left_in_place {
            self.left_in_place.insert(name.clone());
        }
        if self.failures.len() < MAX_REPORTED_FILE_FAILURES {
            self.failures.push(FileFailure {
                relative_path: name.text.clone(),
                reason,
                raw_relative_path: name.raw.clone(),
                left_in_place,
                left_unknown: left.is_none(),
                path_shortened: false,
                unread,
                same_file_as: None,
                entry_kind: kind,
                link_failure: crate::generated::LinkFailure::None,
            });
        }
        // TREE_FIDELITY D7 (slice 3), slice 5: what it is, exactly, where it
        // is no file.
        if kind != crate::generated::ManifestEntryKind::File {
            self.kinds
                .get_or_insert_with(Default::default)
                .insert(name.clone(), kind);
        }
        self.failed.insert(name);
    }

    /// TREE_FIDELITY D7 (slice 3): record the failure of a DIRECTORY's
    /// entry — one that could not be made, or at whose name something else
    /// stands — by its exact name, said as a directory's
    /// ([`FileFailure::entry_kind`]). It left nothing of this run's behind.
    pub fn record_directory_failure(
        &mut self,
        name: impl Into<EntryName>,
        reason: impl Into<String>,
    ) {
        self.record_failure_as(
            name.into(),
            reason.into(),
            Some(false),
            false,
            crate::generated::ManifestEntryKind::Directory,
        );
    }

    /// TREE_FIDELITY D5, D7 (slice 5): record the failure of a LINK's entry
    /// — one not made, or at whose name something stands in its way — by its
    /// exact name, said as a link's ([`FileFailure::entry_kind`]), and, where
    /// the reason is the link's own, of what kind it is
    /// ([`FileFailure::link_failure`]). It left nothing of this run's behind.
    pub fn record_link_failure(
        &mut self,
        name: impl Into<EntryName>,
        failure: crate::generated::LinkFailure,
        reason: impl Into<String>,
    ) {
        let sampled = self.failures.len();
        self.record_failure_as(
            name.into(),
            reason.into(),
            Some(false),
            false,
            crate::generated::ManifestEntryKind::Link,
        );
        if self.failures.len() > sampled {
            if let Some(entry) = self.failures.last_mut() {
                entry.link_failure = failure;
            }
        }
    }

    /// TRANSFER_RULINGS T2: record one clash — a name not copied because
    /// the destination file it leads to is one this run vouched for under
    /// another name. A failure of its own kind (exit 2), with both names
    /// exact; and, past the reported sample, kept whole in [`Self::clashes`].
    pub fn record_clash(&mut self, clash: &crate::claims::SameFile) {
        self.record_clash_as(clash, crate::generated::ManifestEntryKind::File);
    }

    /// TREE_FIDELITY D8 (slice 5): [`Self::record_clash`] for an entry of
    /// `kind` — a link's, said as a link's.
    pub fn record_clash_as(
        &mut self,
        clash: &crate::claims::SameFile,
        kind: crate::generated::ManifestEntryKind,
    ) {
        let sampled = self.failures.len();
        let words = if kind == crate::generated::ManifestEntryKind::Link {
            format!(
                "the link is not made: at the destination {} is the same name as {}, which this \
                 run carried, and is not made over it",
                clash.name.shown(),
                clash.other.shown()
            )
        } else {
            clash.to_string()
        };
        self.record_failure_as(clash.name.clone(), words, Some(false), false, kind);
        if self.failures.len() > sampled {
            if let Some(entry) = self.failures.last_mut() {
                entry.same_file_as = Some(clash.other.clone());
            }
        }
        self.clashes.push(clash.clone());
    }

    /// Every clash recorded, whole — the report's sample holds at most
    /// [`MAX_REPORTED_FILE_FAILURES`] failures of every kind.
    pub fn clashes(&self) -> &[crate::claims::SameFile] {
        &self.clashes
    }

    /// TRANSFER_RULINGS T2: the clashes in wire form, bounded by
    /// [`MAX_WIRE_CLASHES_ENCODED_BYTES`] — `(clashes, truncated)`.
    pub fn wire_clashes(&self) -> (Vec<crate::generated::FileClash>, bool) {
        clashes_to_wire(&self.clashes)
    }

    /// cr-ssc6-1: count failures the peer could not name (a scoped scan's
    /// overflow past the wire budget). They raise `files_failed_total`
    /// without a name, so the report's elided count carries them and
    /// `file_failed` answers conservatively for the rest of the session.
    pub fn record_unnamed_failures(&mut self, count: u64) {
        self.files_failed_total = self.files_failed_total.saturating_add(count);
    }

    /// cr-fix2-2: whether this outcome counts failures it cannot name —
    /// `files_failed_total` exceeds the names it holds. A retry set built
    /// from such an outcome is inexact by construction, whatever the wire
    /// budget says, and must be reported as truncated so the initiator
    /// carries the unnamed remainder forward instead of letting a later
    /// clean pass erase it. (One name failed twice in a session — a
    /// manifest that names one entry twice — is one name for two failures,
    /// and counts so too.)
    pub fn has_unnamed_failures(&self) -> bool {
        self.files_failed_total > self.failed.len() as u64
    }

    /// Whether this outcome failed the entry `name`.
    ///
    /// Exact for the outcome of one payload, however many members that
    /// payload failed (pfc-3): a tar shard past the reported-list cap
    /// still answers `false` for the members that landed, so the
    /// progress lane completes them. Since cr-ssc1-1 a merged outcome
    /// carries the exact failed set too (the mirror shield needs it), so
    /// it answers per entry as well; only an outcome whose total exceeds
    /// the names it holds — a wire-decoded summary past the report cap —
    /// answers `true` for every entry rather than let a failed file be
    /// reported complete.
    pub fn file_failed(&self, name: &(impl Named + ?Sized)) -> bool {
        if self.has_unnamed_failures() {
            return true;
        }
        self.failed.contains(name.exact_name())
    }

    pub fn merge(&mut self, other: &SinkOutcome) {
        self.files_written += other.files_written;
        self.bytes_written += other.bytes_written;
        self.merge_failures(other);
    }

    /// Fold in `other`'s failure report without its written totals, for a
    /// caller that keeps those per lane (the session counts writes lane by
    /// lane but reports failures as one bounded list).
    ///
    /// The exact failed set IS folded in (cr-ssc1-1, SOURCE_SIDE_CONTAINMENT
    /// A19): the mirror pass needs the exact, uncapped set of failed entries
    /// to shield their destination subtrees from deletion, and an exact set
    /// also lets [`SinkOutcome::file_failed`] answer per entry on a merged
    /// outcome. Only the wire report (`failures`) stays bounded.
    pub fn merge_failures(&mut self, other: &SinkOutcome) {
        self.files_failed_total = self
            .files_failed_total
            .saturating_add(other.files_failed_total);
        let room = MAX_REPORTED_FILE_FAILURES.saturating_sub(self.failures.len());
        self.failures
            .extend(other.failures.iter().take(room).cloned());
        self.failed.extend(other.failed.iter().cloned());
        self.left_in_place
            .extend(other.left_in_place.iter().cloned());
        self.removed_incomplete
            .extend(other.removed_incomplete.iter().cloned());
        self.left_unknown.extend(other.left_unknown.iter().cloned());
        self.left_unknown_total = self
            .left_unknown_total
            .saturating_add(other.left_unknown_total);
        self.unread.extend(other.unread.iter().cloned());
        if let Some(theirs) = other.kinds.as_deref() {
            self.kinds
                .get_or_insert_with(Default::default)
                .extend(theirs.iter().map(|(name, kind)| (name.clone(), *kind)));
        }
        self.clashes.extend(other.clashes.iter().cloned());
    }

    /// cr-rework-1: the failed entries named by their text whose failure
    /// left this run's own incomplete copy at the destination, in wire form
    /// — sorted, bounded by [`MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES`],
    /// `(paths, truncated)`. Those whose names are not text are in
    /// [`Self::wire_left_in_place_raw`].
    pub fn wire_left_in_place(&self) -> (Vec<String>, bool) {
        wire_text_set(
            self.left_in_place.iter().filter(|name| name.raw.is_none()),
            MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES,
        )
    }

    /// JOB_LOGS review cr-jl4fix2-1: the left-in-place entries whose names
    /// are not text, by their exact bytes, in wire form — sorted, bounded
    /// like the text set, `(entries, truncated)`.
    pub fn wire_left_in_place_raw(&self) -> (Vec<Vec<u8>>, bool) {
        wire_raw_set(
            self.left_in_place.iter().filter_map(EntryName::raw),
            MAX_WIRE_LEFT_IN_PLACE_ENCODED_BYTES,
        )
    }

    /// The leftover account in wire form: the leftovers by text and by
    /// bytes, and whether the account is inexact — either list cut short,
    /// or (cr-ecm37-3) a failure whose disposition is not known that
    /// `reported`, the wire report, does not carry with its flag: past the
    /// report's cap, or with its path shortened, no entry names it.
    pub fn wire_left_account(
        &self,
        reported: &[crate::generated::FileFailure],
    ) -> (Vec<String>, Vec<Vec<u8>>, bool) {
        let (text, raw, truncated) = wire_name_lists(&self.left_in_place, false);
        // cr-ecm38-5: an entry linked to its exact name says it, shortened
        // or not (cr-ecm37-5).
        let said = reported
            .iter()
            .filter(|failure| {
                failure.left_unknown && (!failure.path_shortened || failure.failed_path_at > 0)
            })
            .count() as u64;
        let unsaid = self.left_unknown_total > said;
        (text, raw, truncated || unsaid)
    }

    /// cr-rework-3: [`SinkOutcome::removed_incomplete`] in wire form: those
    /// named by their text, and (manifest-key-display-text) those whose
    /// names are not text by their bytes, the two in the one budget the
    /// text list had — `(paths, raw, truncated)`.
    pub fn wire_removed_incomplete(&self) -> (Vec<String>, Vec<Vec<u8>>, bool) {
        wire_name_lists(&self.removed_incomplete, true)
    }

    /// Every entry this outcome recorded as failed — uncapped, exact (the
    /// wire report is the bounded view of the same set).
    pub fn failed_names(&self) -> &std::collections::HashSet<EntryName> {
        &self.failed
    }

    /// cr-r50-1: what a mirror's deletions leave alone, each failed entry by
    /// its exact name — `(texts, raw)`: those whose names are text, by their
    /// text; and apart, those whose names are not, each shielded by its bytes
    /// and not by its text, which is another name. Uncapped, as
    /// [`Self::failed_names`].
    pub(crate) fn deletion_shield(
        &self,
    ) -> (
        std::collections::HashSet<String>,
        Vec<crate::mirror_planner::RawNamedEntry>,
    ) {
        let mut texts: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut raw: Vec<crate::mirror_planner::RawNamedEntry> = Vec::new();
        for name in &self.failed {
            match &name.raw {
                Some(bytes) => raw.push(crate::mirror_planner::RawNamedEntry {
                    text: name.text.clone(),
                    raw: bytes.clone(),
                }),
                None => {
                    texts.insert(name.text.clone());
                }
            }
        }
        raw.sort_by(|a, b| (&a.raw, &a.text).cmp(&(&b.raw, &b.text)));
        (texts, raw)
    }

    /// ssc-6: the exact failed set for the initiator's retry passes,
    /// bounded by encoded bytes rather than by entry count — a retry set
    /// is a work list, not a report, so it carries every entry it can and
    /// says when it could not carry them all (`(paths, truncated)`).
    pub fn wire_failed_paths(&self) -> (Vec<String>, bool) {
        let (paths, _, truncated) = self.wire_failed_identities();
        (paths, truncated)
    }

    /// cr-ecm36-4: the exact failed set in wire form, one entry for each
    /// failed entry by its exact name — `(paths, raw at their places,
    /// truncated)`; no raw list at all when every name is text. Two names of
    /// one text are two entries, each with its own bytes.
    pub fn wire_failed_identities(&self) -> (Vec<String>, Vec<Vec<u8>>, bool) {
        let mut paths: Vec<String> = Vec::new();
        let mut raw: Vec<Vec<u8>> = Vec::new();
        let mut remaining = MAX_WIRE_FAILED_PATHS_ENCODED_BYTES;
        // cr-fix2-2: failures with no name (a scoped scan's dropped
        // overflow) make the set inexact even when every named entry fits —
        // say so, or a later clean retry pass would clear failures no pass
        // was ever given.
        let mut truncated = self.has_unnamed_failures();
        // Deterministic order: the report's order for the named ones,
        // then the rest sorted, so a retry set is reproducible.
        let mut ordered: Vec<&EntryName> = Vec::with_capacity(self.failed.len());
        let mut placed: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
        for failure in &self.failures {
            let exact = crate::entry_name::exact_of(
                &failure.relative_path,
                failure.raw_relative_path.as_deref(),
            );
            if let Some(name) = self.failed.get(exact) {
                if placed.insert(name.exact()) {
                    ordered.push(name);
                }
            }
        }
        let mut rest: Vec<&EntryName> = self
            .failed
            .iter()
            .filter(|name| !placed.contains(name.exact()))
            .collect();
        rest.sort();
        ordered.extend(rest);
        for name in ordered {
            // 4 bytes of envelope per repeated string entry is a safe
            // over-estimate (tag + length varint); a name's bytes are never
            // more than its text's.
            let cost = name.text.len().saturating_add(4);
            if cost > remaining {
                truncated = true;
                break;
            }
            remaining -= cost;
            paths.push(name.text.clone());
            raw.push(name.raw_or_empty());
        }
        if raw.iter().all(Vec::is_empty) {
            raw.clear();
        }
        (paths, raw, truncated)
    }

    /// cr-r49-1: whether each of `paths` (with `raw` at their places, or
    /// none) — the list [`wire_failed_identities`](Self::wire_failed_identities)
    /// gave — is an entry the source's scan could not read, at its place;
    /// no list at all when none is.
    pub fn wire_failed_unread(&self, paths: &[String], raw: &[Vec<u8>]) -> Vec<bool> {
        if self.unread.is_empty() {
            return Vec::new();
        }
        let marks: Vec<bool> = paths
            .iter()
            .enumerate()
            .map(|(at, path)| {
                let bytes = raw.get(at).map(Vec::as_slice).unwrap_or_default();
                self.unread
                    .contains(EntryName::from_wire(path, bytes).exact())
            })
            .collect();
        if marks.iter().any(|unread| *unread) {
            marks
        } else {
            Vec::new()
        }
    }

    /// TREE_FIDELITY D7 (slice 3), slice 5: what each of `paths` (with `raw`
    /// at their places, or none) — the list
    /// [`wire_failed_identities`](Self::wire_failed_identities) gave — is the
    /// entry of, at its place (`TransferSummary.failed_paths_kind`); no list
    /// at all when every one is a file's.
    pub fn wire_failed_kinds(&self, paths: &[String], raw: &[Vec<u8>]) -> Vec<i32> {
        let Some(kinds) = self.kinds.as_deref() else {
            return Vec::new();
        };
        let marks: Vec<i32> = paths
            .iter()
            .enumerate()
            .map(|(at, path)| {
                let bytes = raw.get(at).map(Vec::as_slice).unwrap_or_default();
                kinds
                    .get(EntryName::from_wire(path, bytes).exact())
                    .map_or(crate::generated::ManifestEntryKind::File as i32, |kind| {
                        *kind as i32
                    })
            })
            .collect();
        if marks
            .iter()
            .any(|kind| *kind != crate::generated::ManifestEntryKind::File as i32)
        {
            marks
        } else {
            Vec::new()
        }
    }

    /// cr-ecm13-3: the exact bytes of each of `paths` — what
    /// [`wire_failed_paths`](Self::wire_failed_paths) gave — whose name is
    /// not text, at its place in that list, and nothing at the place of
    /// one that is. No list at all when every name is text. (Bounded with
    /// the paths: a name's bytes are never more than its text's.)
    pub fn wire_failed_paths_raw(&self, paths: &[String]) -> Vec<Vec<u8>> {
        let (listed, raw, _) = self.wire_failed_identities();
        debug_assert_eq!(listed.as_slice(), paths, "the list wire_failed_paths gave");
        raw
    }

    pub fn wire_failures(&self) -> Vec<crate::generated::FileFailure> {
        self.wire_failures_linked(&[], &[])
    }

    /// cr-ecm37-5: [`wire_failures`](Self::wire_failures), each entry linked to
    /// its exact name's place in `paths` (with `raw` at their places, or none)
    /// — the failed-path list the same summary carries — so a path shortened
    /// for the wire is read back as the name it is.
    pub fn wire_failures_linked(
        &self,
        paths: &[String],
        raw: &[Vec<u8>],
    ) -> Vec<crate::generated::FileFailure> {
        use prost::Message as _;
        let place_of = report_links(paths, raw);

        let mut wire: Vec<crate::generated::FileFailure> = Vec::new();
        let mut remaining = MAX_WIRE_FAILURES_ENCODED_BYTES;
        for failure in self.failures.iter().take(MAX_REPORTED_FILE_FAILURES) {
            let mut entry = failure.to_wire();
            entry.failed_path_at = place_of(failure);
            let cost = entry
                .encoded_len()
                .saturating_add(WIRE_FAILURE_ENVELOPE_BYTES);
            // Trailing entries are dropped whole, never squeezed: a
            // report is a prefix of the record in record order, so the
            // first failures — the ones that explain what went wrong —
            // are the ones that survive. The compile-time assertion on
            // the constants guarantees the first entry always fits, so a
            // non-zero count never ships an empty list.
            let Some(left) = remaining.checked_sub(cost) else {
                break;
            };
            remaining = left;
            wire.push(entry);
        }
        wire
    }
}

/// True while a per-file failure under `dst_root` is still attributable
/// to one file. Destination-root unavailability is not (every payload in
/// the session fails identically), so it stays session-fatal: a joined
/// wire path needs the root to be a directory, and the single-file
/// destination convention (empty wire path — the root IS the file) needs
/// the root's parent. A parent mkdir for one file's own subpath under a
/// live root is that file's failure.
fn destination_root_live(dst_root: &Path, relative_path: &str) -> bool {
    if relative_path.is_empty() {
        return dst_root
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty() || parent.is_dir());
    }
    dst_root.is_dir()
}

/// Raw OS error codes that mean "this volume refuses writes" rather
/// than "this one path was refused" — write-protection and exhaustion
/// alike. Checked alongside the portable [`std::io::ErrorKind`]
/// spellings ([`std::io::ErrorKind::ReadOnlyFilesystem`],
/// [`std::io::ErrorKind::StorageFull`],
/// [`std::io::ErrorKind::QuotaExceeded`]): the kinds are what std names,
/// the numeric codes are what the OS actually returned and stay correct
/// even where a platform's std mapping does not name the kind. The code
/// namespaces are per-platform and overlap with unrelated meanings —
/// unix 19 is `ENODEV` where Windows 19 is `ERROR_WRITE_PROTECT`, unix
/// 30 is `EROFS` where Windows 30 is `ERROR_READ_FAULT`, unix 39 is
/// `ENOTEMPTY` (an ordinary per-file error) where Windows 39 is
/// `ERROR_HANDLE_DISK_FULL` — so each list is cfg-gated to its own
/// platform instead of merged into one set.
///
/// `EDQUOT` is deliberately absent from the raw lists: its number is not
/// portable across unix (122 on Linux, 69 on macOS/BSD), so one
/// unix-wide list would either miss it or claim an unrelated code, while
/// std maps it to [`std::io::ErrorKind::QuotaExceeded`] on every unix.
#[cfg(unix)]
const VOLUME_UNWRITABLE_OS_ERRORS: &[i32] = &[
    30, // EROFS
    28, // ENOSPC
];
#[cfg(windows)]
const VOLUME_UNWRITABLE_OS_ERRORS: &[i32] = &[
    19,  // ERROR_WRITE_PROTECT
    112, // ERROR_DISK_FULL
    39,  // ERROR_HANDLE_DISK_FULL
];
#[cfg(not(any(unix, windows)))]
const VOLUME_UNWRITABLE_OS_ERRORS: &[i32] = &[];

/// True when this one `io::Error` reports volume-level unwritability:
/// the medium refuses writes (read-only mount, write-protected disk), or
/// it has no room left for them (cr-pfc3-1: full volume, exhausted
/// quota).
fn io_error_says_volume_unwritable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ReadOnlyFilesystem
            | std::io::ErrorKind::StorageFull
            | std::io::ErrorKind::QuotaExceeded
    ) || error
        .raw_os_error()
        .is_some_and(|code| VOLUME_UNWRITABLE_OS_ERRORS.contains(&code))
}

/// cr-pfc2-1 + cr-pfc3-1: true when `error`'s chain carries a
/// volume-level unwritability signal — read-only filesystem,
/// write-protected medium, exhausted volume or quota.
/// That is a root-wide condition wearing a per-file error's clothes:
/// [`destination_root_live`] sees a perfectly good directory (a
/// read-only mount still reads as one), so without this check every
/// payload's write failure would be contained and a mirror to a
/// read-only mount would write nothing, delete nothing — a write-failed
/// file stays in the source manifest, so it is never extraneous — and
/// report success. The whole chain is walked because every write site
/// wraps its `io::Error` in `with_context` before the classifier sees
/// it.
///
/// Exhaustion (cr-pfc3-1) belongs to the same class: a destination that
/// fills mid-run fails every remaining payload identically — inside a
/// tar shard that is potentially thousands of members — so containing
/// those would let a mirror report success over a demonstrably
/// incomplete backup. The deliberate trade is that a transient `ENOSPC`
/// (space freed again later in the same run) loses per-file
/// continuation; re-running converges once there is room, whereas a
/// falsely successful mirror does not.
fn volume_unwritable(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(io_error_says_volume_unwritable)
    })
}

/// True while `error` is still attributable to exactly one file under
/// `dst_root`: the destination root is live AND the failure is not a
/// volume-level condition every other payload of the session would hit
/// identically. Both halves must hold — the root check alone cannot see
/// a read-only mount, and the error-kind check alone cannot see a root
/// that vanished.
///
/// Every containment decision in the transfer — single files, resume
/// records, and tar-shard members — routes through this one predicate so
/// the shard paths and the single-file paths can never drift apart on
/// what is per-file and what is session-fatal.
pub(super) fn failure_is_containable(
    dst_root: &Path,
    relative_path: &str,
    error: &eyre::Report,
) -> bool {
    destination_root_live(dst_root, relative_path) && !volume_unwritable(error)
}

/// TREE_FIDELITY slice 2 (dest-link-out-ends-run's known gap): a writer's
/// own containment check refused an entry for what the destination HOLDS at
/// its place — a link come there since the comparison, leading out, or a
/// part that cannot be looked up ([`crate::path_safety::Uncontained`]). That
/// is the entry's failure and no other's: the operator's words for it, as
/// the comparison gives them. `None` for any other refusal — a path the
/// peer sent that is itself hostile stays the session's. Told by its type,
/// never by its words (D-2026-11-24-1).
fn entry_refused(dst_root: &Path, relative_path: &str, error: &eyre::Report) -> Option<String> {
    error
        .downcast_ref::<crate::path_safety::Uncontained>()
        .map(|uncontained| uncontained.for_the_operator(dst_root, relative_path))
}

#[cfg(test)]
pub(crate) type BeforeAWriterChecks = Arc<dyn Fn(&Path) + Send + Sync>;

/// Test seam (TREE_FIDELITY slice 2): hooks run just before a writer checks
/// an entry's place at the destination — after the comparison granted it —
/// each keyed by a path the entry's starts with, for a test to put a link
/// there. Production never sets it.
#[cfg(test)]
pub(crate) static BEFORE_A_WRITER_CHECKS: std::sync::Mutex<Vec<(PathBuf, BeforeAWriterChecks)>> =
    std::sync::Mutex::new(Vec::new());

fn before_a_writer_checks(_dst_root: &Path, _relative_path: &str) {
    #[cfg(test)]
    {
        let at = _dst_root.join(_relative_path);
        let hooks: Vec<BeforeAWriterChecks> = BEFORE_A_WRITER_CHECKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| at.starts_with(under))
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(&at);
        }
    }
}

/// Test helper (TREE_FIDELITY slice 2): before the first writer's check of
/// an entry beneath `dst_root/name` — after the comparison granted it — that
/// directory is exchanged for a link to `to` (moved aside to
/// `dst_root/name.saved`).
#[cfg(all(test, unix))]
pub(crate) fn a_link_put_in_place_before_the_writer_checks(
    dst_root: &Path,
    name: &str,
    to: &Path,
) -> impl Drop {
    struct Cleared(PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = BEFORE_A_WRITER_CHECKS.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    let (at, saved, to) = (
        dst_root.join(name),
        dst_root.join(format!("{name}.saved")),
        to.to_path_buf(),
    );
    let hook_at = at.clone();
    // Once, however many writers meet it at once: each waits until the link
    // stands.
    let once = std::sync::Once::new();
    BEFORE_A_WRITER_CHECKS.lock().unwrap().push((
        at.clone(),
        Arc::new(move |_: &Path| {
            once.call_once(|| {
                if std::fs::symlink_metadata(&hook_at).is_ok_and(|found| found.is_dir()) {
                    std::fs::rename(&hook_at, &saved).expect("move the directory aside");
                    std::os::unix::fs::symlink(&to, &hook_at).expect("a link in its place");
                }
            });
        }),
    ));
    Cleared(at)
}

/// diff-resolve-uncached: the containment cache a sink's checks resolve
/// through, told at the sink's making whether its writes are beneath a root
/// it holds — the anchored proofs, held for the session — or not (Windows;
/// a root that holds no directory): sf-3d's, of one parent each.
fn containment_for(within: Option<&crate::copy::Within>) -> crate::path_safety::ContainedPathCache {
    if within.is_some_and(crate::copy::Within::holds_a_directory) {
        crate::path_safety::ContainedPathCache::beneath_a_held_root()
    } else {
        crate::path_safety::ContainedPathCache::new()
    }
}

/// Classify one file's write error: a recorded [`FileFailure`] the
/// caller reports while continuing with the next file, or the same error
/// back when the destination root itself, or the volume under it, is the
/// problem. Only call this where the error is attributable to exactly
/// one file — path-safety violations, transport errors and
/// destination-root failures must keep returning `Err` (session-fatal).
/// Callers resolve and containment-check the destination first, so a
/// hostile path can never arrive here.
fn per_file_failure(
    dst_root: &Path,
    name: impl Into<EntryName>,
    error: eyre::Report,
) -> Result<SinkOutcome> {
    let name = name.into();
    if let Some(clash) = crate::claims::same_file_of(&error) {
        // TRANSFER_RULINGS T2: a clash is this entry's failure whatever the
        // root's state — nothing of it was written.
        let mut outcome = SinkOutcome::default();
        outcome.record_clash(clash);
        return Ok(outcome);
    }
    if failure_is_containable(dst_root, &name.text, &error) {
        Ok(SinkOutcome::failed_leaving(
            name,
            format!("{error:#}"),
            leaves_in_place(&error),
        ))
    } else {
        Err(error)
    }
}

/// One shard member's write result carrying the verdict already taken on
/// it. Produced by [`classify_shard_member`] in the worker that wrote the
/// member and consumed by [`fold_shard_member_results`], which re-derives
/// nothing.
///
/// cr-pfc3-2: [`failure_is_containable`] probes live destination state,
/// so classifying a shard's members only after every worker has finished
/// judges the destination as it is *then*, not as the failing write saw
/// it. A destination root that dropped mid-shard and reconnected (SMB) or
/// was recreated before the fold had its root-caused member errors
/// reclassified as one file's failure each, and the mirror reported
/// "incomplete" over a destination that had actually died. The verdict
/// therefore travels with the member from the moment the error existed.
pub(super) enum ClassifiedMember<S> {
    /// The member landed: payload bytes plus its writer's observation
    /// sample.
    Written(u64, S),
    /// The member failed and the shared classifier read that failure as
    /// attributable to this member alone: recorded, shard continues.
    /// `removed`: its incomplete copy was removed (cr-rework-3).
    Contained { error: eyre::Report, removed: bool },
    /// The member failed and the shared classifier read that failure as
    /// root-wide or volume-level: session-fatal, exactly as on the
    /// single-file paths.
    Fatal(eyre::Report),
}

/// Take one shard member's verdict *where its failure happened* — inside
/// the worker that wrote it, while the destination is still in the state
/// that write saw (cr-pfc3-2).
///
/// This is the only place a shard member is classified, and it decides
/// through the same [`failure_is_containable`] predicate the single-file
/// paths use, so the shard writers can never drift from them on what is
/// per-file and what is session-fatal.
pub(super) fn classify_shard_member<S>(
    dst_root: &Path,
    relative_path: &str,
    result: std::result::Result<(u64, S), FailedWrite>,
) -> ClassifiedMember<S> {
    match result {
        Ok((bytes, sample)) => ClassifiedMember::Written(bytes, sample),
        // TRANSFER_RULINGS T2: a clash is the member's own failure.
        Err(failed) if crate::claims::same_file_of(&failed.error).is_some() => {
            ClassifiedMember::Contained {
                error: failed.error,
                removed: failed.removed,
            }
        }
        Err(failed) if failure_is_containable(dst_root, relative_path, &failed.error) => {
            ClassifiedMember::Contained {
                error: failed.error,
                removed: failed.removed,
            }
        }
        Err(failed) => ClassifiedMember::Fatal(failed.error),
    }
}

/// One in-flight single-file record at a sink (contract v7,
/// `docs/plan/SOURCE_SIDE_CONTAINMENT.md` D-A). The record's body is
/// appended through [`RecordWriter::write`] / [`RecordWriter::write_from`]
/// and the record ends with exactly one of [`RecordWriter::commit`] (the
/// source's ok terminator arrived and the body is complete) or
/// [`RecordWriter::abort`] (the source's failed terminator arrived).
/// Nothing is finalised — stamped, counted, reported complete — before
/// `commit`; a writer dropped without either (cancellation) leaves no
/// half-written file that looks finished.
#[async_trait]
pub trait RecordWriter: Send {
    /// Append body bytes.
    async fn write(&mut self, bytes: &[u8]) -> Result<()>;

    /// Append body bytes from `reader` until it ends, returning how many
    /// were consumed. The default chunks through [`Self::write`]; sinks
    /// with an overlapped receive path override it.
    async fn write_from(
        &mut self,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<u64> {
        use tokio::io::AsyncReadExt as _;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let got = reader.read(&mut buf).await?;
            if got == 0 {
                return Ok(total);
            }
            self.write(&buf[..got]).await?;
            total += got as u64;
        }
    }

    /// Body bytes appended so far.
    fn written(&self) -> u64;

    /// The source ended the record ok: finalise it. A writer that was
    /// discarding (a contained destination failure at open, A16) reports
    /// that file's failure here instead of a written file.
    async fn commit(self: Box<Self>) -> Result<SinkOutcome>;

    /// The source ended the record failed: discard what was written and
    /// report the file failed with `reason`.
    async fn abort(self: Box<Self>, reason: &str) -> Result<SinkOutcome>;
}

/// A pluggable write backend for the transfer pipeline.
///
/// Implementations receive [`PreparedPayload`] items produced by a [`TransferSource`]
/// and write them to a destination (local filesystem, TCP stream, etc.).
#[async_trait]
pub trait TransferSink: Send + Sync {
    /// Write a single prepared payload to the destination.
    async fn write_payload(&self, payload: PreparedPayload) -> Result<SinkOutcome>;

    /// Contract v7 (D-F): whether this destination can create a file whose
    /// name is not valid UTF-8 from its raw bytes. The session asks once
    /// at manifest intake; a `false` makes every raw-named entry a
    /// reported per-file failure that is never granted. Defaults to
    /// `true` for sinks that hold no filesystem of their own (counters,
    /// relays, test doubles); [`FsTransferSink`] answers for its host.
    fn can_store_raw_names(&self) -> bool {
        true
    }

    /// cr-win-1: a resume block record for `relative_path`, manifested at
    /// `total_size`, is about to patch its partial in place — called
    /// before each block, so it must be idempotent. [`FsTransferSink`]
    /// holds the partial one byte longer than the source until the
    /// completion record truncates and stamps it: a same-size file whose
    /// patch is interrupted (a failed block, a dropped session, a killed
    /// process) would otherwise keep the source's size with a write-time
    /// mtime and pass for a finished copy on every later compare. Sinks
    /// without a filesystem ignore it.
    async fn hold_resume_partial(&self, name: &EntryName, total_size: u64) -> Result<()> {
        let _ = (name, total_size);
        Ok(())
    }

    /// cr-ecm20-2: what the block hashes this end sent for
    /// `relative_path` were made of — the file as it was hashed, or none,
    /// every block to come. The hold before the first block goes by it.
    /// Sinks without a filesystem ignore it.
    fn note_resume_baseline(&self, name: &EntryName, baseline: ResumeBaseline) {
        let _ = (name, baseline);
    }

    /// Open one single-file record (contract v7). Returns `Err` only for
    /// the session-fatal classes (path safety, destination root, volume,
    /// transport); a failure attributable to this one file — the
    /// destination path cannot be created — returns a writer that
    /// consumes the body and reports the file failed at `commit`
    /// (today's drain-then-contain, kept). Outbound-only sinks inherit
    /// the default error implementation.
    async fn begin_record<'a>(&'a self, header: &FileHeader) -> Result<Box<dyn RecordWriter + 'a>> {
        eyre::bail!(
            "{} does not support streamed records (called for {})",
            std::any::type_name::<Self>(),
            header.relative_path
        )
    }

    /// Stream one whole file record from a borrowed async reader that
    /// yields exactly `header.size` bytes: `begin_record`, the body,
    /// `commit`. A reader that ends short is an error (the record could
    /// not complete at `header.size`), exactly as the pre-v7 receive
    /// behaved. Kept as the convenience the local wrappers and the sink
    /// tests drive; the wire receivers drive the writer themselves so the
    /// source's terminator decides commit or abort.
    async fn write_file_stream(
        &self,
        header: &FileHeader,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<SinkOutcome> {
        use tokio::io::AsyncReadExt as _;
        let mut writer = self.begin_record(header).await?;
        let mut bounded = reader.take(header.size);
        let got = writer.write_from(&mut bounded).await?;
        if got != header.size {
            // Drop the writer before reporting: its guard discards the
            // partial, and the record cannot be completed at size.
            drop(writer);
            eyre::bail!(
                "unexpected EOF: {got} bytes received, {} expected (record for {})",
                header.size,
                header.relative_path
            );
        }
        writer.commit().await
    }

    /// The SOURCE will not deliver `relative_path` (a v7 skip record).
    /// The default forgets what the sink noted for the file
    /// ([`Self::forget_resume`], cr-ecm27-5) and reports it failed; a sink
    /// that tracks granted needs overrides it to move the need to `Failed`
    /// first, and hands the skip on.
    async fn skip_record(&self, name: &EntryName, reason: &str) -> Result<SinkOutcome> {
        self.forget_resume(name);
        Ok(SinkOutcome::failed(name, reason))
    }

    /// cr-ecm25-6: the record for `relative_path` closed without this sink
    /// having been asked — the source skipped the file: what it noted for
    /// it goes. A sink that wraps another passes it on; one that notes
    /// nothing ignores it.
    fn forget_resume(&self, name: &EntryName) {
        let _ = name;
    }

    /// The SOURCE closed `relative_path`'s resume record failed (a v7
    /// `BLOCK_COMPLETE` with `ok = false`): the partial stays unstamped
    /// and the file is reported failed. Same override rule as
    /// [`Self::skip_record`]; a sink that wraps another passes it on, and
    /// one that holds the partial lets it go (cr-ecm22-5).
    async fn fail_resume_record(&self, name: &EntryName, reason: &str) -> Result<SinkOutcome> {
        Ok(SinkOutcome::failed(name, reason))
    }

    /// A sink that keys record ordering per inbound connection returns
    /// a view of itself bound to that lane (contract v7: one lane per
    /// data-plane socket); every other sink is lane-agnostic and returns
    /// `None`, and the caller keeps using it directly.
    fn for_lane(&self, _epoch: u32, _socket_id: u32) -> Option<Arc<dyn TransferSink>> {
        None
    }

    /// TREE_FIDELITY D2, D5 (slice 3): make the directories the source
    /// carries that the destination's diff found nothing at — each as a
    /// parent is made, beneath the root this sink holds. One that cannot be
    /// made fails as itself, said as a directory, and the rest are made.
    /// Sinks that hold no filesystem, and one that writes nothing, make
    /// none.
    async fn make_directories(&self, directories: Vec<FileHeader>) -> Result<SinkOutcome> {
        let _ = directories;
        Ok(SinkOutcome::default())
    }

    /// TREE_FIDELITY D9 (slice 3): how many directories this sink has made
    /// so far — every one, a parent made for a file among them. Zero for a
    /// sink that holds no filesystem.
    fn directories_made(&self) -> u64 {
        0
    }

    /// TREE_FIDELITY D5 (slice 5): make the links the source carries that
    /// the destination's diff found nothing at — each in the directory that
    /// is to hold it, held beneath the root this sink holds (`symlinkat`),
    /// never by a path resolved again, and without what it points to being
    /// looked at. One that cannot be made fails as itself, said as a link's,
    /// and the rest are made; a filesystem that makes none is found once, by
    /// the first, and every other fails in that kind unasked. Sinks that hold
    /// no filesystem, and one that writes nothing, make none.
    ///
    /// TREE_FIDELITY D7, D8: each with what its comparison found at its name
    /// to replace — removed only while it is still that, and never one this
    /// run vouched for under another name — and each made, replaced or found
    /// standing claimed by what it is under its own name.
    async fn make_links(&self, links: Vec<crate::link::LinkToMake>) -> Result<SinkOutcome> {
        let _ = links;
        Ok(SinkOutcome::default())
    }

    /// TREE_FIDELITY D9 (slice 5): how many links this sink has made so far.
    /// Zero for a sink that holds no filesystem.
    fn links_made(&self) -> u64 {
        0
    }

    /// diff-resolve-uncached: the containment cache this sink's writers
    /// resolve through, for the session's comparison to resolve through
    /// the same — one belief about the destination, proven once. `None`
    /// for a sink that holds no filesystem.
    fn containment(&self) -> Option<Arc<crate::path_safety::ContainedPathCache>> {
        None
    }

    /// Signal that all payloads have been sent. Flushes buffers, sends terminators, etc.
    /// Default implementation is a no-op.
    async fn finish(&self) -> Result<()> {
        Ok(())
    }

    /// Destination root path (if applicable).
    fn root(&self) -> &Path;

    /// TREE_FIDELITY D10 (slice 2): the destination's root as this sink
    /// holds it — what its writers write beneath, and where `mirror`'s
    /// delete pass starts — or `None` for a sink that holds none (no
    /// filesystem of its own, or a root it could not hold).
    fn held_root(&self) -> Option<Arc<crate::copy::Within>> {
        None
    }
}

// ---------------------------------------------------------------------------
// FsTransferSink — local filesystem writer
// ---------------------------------------------------------------------------

/// TREE_FIDELITY D7 (slice 3): what is said of a directory the destination
/// could not make — for people; the failure's kind is carried
/// ([`FileFailure::entry_kind`]).
fn directory_not_made(error: &std::io::Error) -> String {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOTDIR) {
        return format!(
            "the directory is not made: something that is not a directory stands at its name \
             or on the way to it, and is not replaced ({error})"
        );
    }
    format!("the directory is not made: {error}")
}

/// TREE_FIDELITY D5 (slice 5): what is said of a link the destination could
/// not make — for people; told by the error's kind and type, never by its
/// words, and the failure's kind is carried ([`FileFailure::entry_kind`]).
fn link_not_made(error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return "the link is not made: something came to its name after the destination was \
                compared, and is not replaced"
            .to_string();
    }
    if crate::path_safety::leads_out_of_the_root(error) {
        return format!(
            "the link is not made: the directory that is to hold it leads out of the \
             destination, and nothing is made there ({error})"
        );
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EXDEV) {
        return "the link is not made: the directory that is to hold it leads out of the \
                destination, and nothing is made there"
            .to_string();
    }
    format!("the link is not made: {error}")
}

/// Configuration for filesystem sink writes.
#[derive(Debug, Clone)]
pub struct FsSinkConfig {
    pub preserve_times: bool,
    pub dry_run: bool,
    pub checksum: Option<ChecksumType>,
    pub resume: bool,
    /// R58-followup: comparison policy the sink uses when deciding
    /// whether to copy a `PreparedPayload::File`. The diff_planner
    /// upstream already filters by `compare_mode`, but
    /// `write_file_payload` re-checks before copying as a defense
    /// layer; pre-fix it called `file_needs_copy_with_checksum_type`
    /// which only knows SizeMtime + Checksum, so `Force` and
    /// `IgnoreTimes` were silently downgraded to SizeMtime and
    /// dropped at the sink layer. The default `SizeMtime` keeps
    /// pre-fix behavior for callers that haven't migrated.
    pub compare_mode: ComparisonMode,
    /// cr-ecm13-1: the session keeps every file that is at the
    /// destination (`--ignore-existing`). A write that fails then never
    /// leaves what it created: a partial kept for a resume would be "a
    /// file that is there" to every later pass and every later run, and
    /// telling it from a file someone put in its place is not something a
    /// retry can do for certain.
    pub ignore_existing: bool,
    /// TRANSFER_RULINGS T2: the run's claims on its destination's files.
    /// Every writer claims the file it opens, under the exact name of the
    /// entry it writes, before it changes anything of it; a file another
    /// name holds is not written ([`crate::claims::SameFile`]). `None`
    /// claims nothing.
    pub claims: Option<Arc<crate::claims::DestinationClaims>>,
}

impl Default for FsSinkConfig {
    fn default() -> Self {
        Self {
            preserve_times: true,
            dry_run: false,
            checksum: None,
            resume: false,
            compare_mode: ComparisonMode::SizeMtime,
            ignore_existing: false,
            claims: None,
        }
    }
}

impl FsSinkConfig {
    /// What a writer of the entry `header` claims with.
    pub(crate) fn claimer(&self, header: &FileHeader) -> crate::claims::Claimer {
        crate::claims::Claimer::new(
            self.claims.as_ref(),
            &header.relative_path,
            header.raw_relative_path.as_deref(),
        )
    }
}

/// Writes files directly to a local filesystem using zero-copy primitives
/// (copy_file_range, sendfile, clonefile, block clone) where available.
pub struct FsTransferSink {
    src_root: PathBuf,
    dst_root: PathBuf,
    /// Canonical form of `dst_root` (or its deepest existing
    /// ancestor) captured once at sink construction time. Every
    /// per-entry write resolves the lexical path under `dst_root`
    /// and then verifies it stays inside `canonical_dst_root`
    /// post-symlink. R46-F3: pre-fix the sink only ran lexical
    /// `safe_join`, so a peer-controlled relative path joined under
    /// a `dst_root/link → /outside` symlink would write outside
    /// the destination root.
    canonical_dst_root: Option<PathBuf>,
    /// cr-ecm37-1: the destination's root as this transfer holds it, from
    /// its start: every file opened and directory made beneath it.
    within: Option<Arc<crate::copy::Within>>,
    /// TREE_FIDELITY D2 (slice 2): a local copy's source root, held from
    /// the start — every file it copies opened beneath it, never through a
    /// link. `None` for a wire receive (no source root).
    source: Option<Arc<crate::rooted::SourceRoot>>,
    config: FsSinkConfig,
    /// Optional byte-level progress sink. When set,
    /// `write_file_stream` passes it into
    /// `receive_stream_double_buffered` so chunk-granularity
    /// writes report cumulative byte progress against the
    /// daemon's per-transfer counter (c-1a). Unset on the CLI
    /// side; the daemon side sets it via
    /// [`FsTransferSink::with_byte_progress`] from
    /// `ActiveJobGuard::bytes_counter()`.
    byte_progress: Option<ByteProgressSink>,
    /// Separate otp-12 high-volume observer. `None` is the exact normal
    /// sink path: no clocks, per-member timing, or output.
    small_file_probe: Option<BoundSmallFileProbe>,
    /// First failure reason per relative path whose resume-block patch
    /// failed. Such a file must never be finalized: the completion record
    /// truncates and stamps the source mtime, so a partially patched
    /// destination would read as converged on every later compare.
    /// Leaving it unstamped is what makes the re-run resume it
    /// (D-2026-07-09-1). The file is reported failed exactly once, at its
    /// completion record, which also drains the entry. One sink instance
    /// serves every socket of a session's receive plane, so this holds
    /// for a file whose blocks and completion arrive on different
    /// sockets.
    /// manifest-key-display-text: every resume map below is keyed by the
    /// entry's exact name, which its records carry.
    failed_resume_reasons: std::sync::Mutex<std::collections::HashMap<EntryName, (String, bool)>>,
    /// TRANSFER_RULINGS T2: of those, the ones that are a clash, by name.
    resume_clashes: std::sync::Mutex<std::collections::HashMap<EntryName, crate::claims::SameFile>>,
    /// Resume partials already held unfinished this session
    /// ([`TransferSink::hold_resume_partial`] runs before every block).
    resume_held: std::sync::Mutex<std::collections::HashSet<EntryName>>,
    /// cr-ecm20-2: what each resumed file's hashes were made of, until its
    /// hold.
    resume_baselines: std::sync::Mutex<std::collections::HashMap<EntryName, ResumeBaseline>>,
    /// cr-ecm20-1, cr-ecm21-4: what each resumed file's hold holds, until
    /// its completion: every block, the completion and a failure's
    /// cleanup go through it.
    resume_files: std::sync::Mutex<std::collections::HashMap<EntryName, HeldPartial>>,
    /// TRANSFER_RULINGS T3, a resume's flush: each resumed file a block has
    /// been written to, until its completion — which flushes only those.
    resume_written: std::sync::Mutex<std::collections::HashSet<EntryName>>,
    /// Successful parent-directory readiness, shared by every receive
    /// worker that owns this session sink. The map lock only protects
    /// lookup/insertion; each parent has its own async once-cell so first
    /// use of distinct directories remains concurrent while simultaneous
    /// files in one directory share a single `create_dir_all` attempt.
    ready_parents:
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::OnceCell<()>>>>,
    /// Session-scoped reuse of the destination containment walk, shared by
    /// every receive worker that owns this sink. sf-3d: `safe_join_contained`
    /// canonicalizes from the filesystem root, so siblings of one directory
    /// each re-read every symlink of the absolute destination prefix —
    /// sf-3a measured 27–35 failed `readlink` calls per received file.
    /// The cache re-proves the no-follow shape of the path below the root
    /// for every file and refuses reuse the moment it changes, so escapes
    /// are refused exactly as before. diff-resolve-uncached: shared with
    /// the session's comparison ([`TransferSink::containment`]).
    containment: Arc<crate::path_safety::ContainedPathCache>,
    /// TREE_FIDELITY D9 (slice 5): the links this sink has made.
    links_made: std::sync::atomic::AtomicU64,
    /// TREE_FIDELITY D5 (slice 5): the filesystems this sink found to make
    /// no links — where it holds no run's claims to note them on — each by
    /// the device of the directory a making was refused in (`tf-5l`).
    links_refused: std::sync::Mutex<std::collections::HashSet<Option<u64>>>,
    /// Test-only proxy for the parent-directory syscall cost. Incremented
    /// immediately before each `create_dir_all` attempt so the sf-3b guard
    /// can pin one readiness check per shared parent without depending on
    /// an OS-specific syscall tracer in CI.
    #[cfg(test)]
    parent_create_attempts: std::sync::atomic::AtomicUsize,
    /// Test-only proxy for the streamed-receive metadata-stamp reopen sf-3c
    /// removed. Incremented immediately before each retained-handle stamp
    /// attempt in `write_file_stream`, so the sf-3c guard can pin that
    /// every streamed file's metadata went through the descriptor it was
    /// written with rather than a fresh by-path open, without depending on
    /// an OS-specific syscall tracer in CI.
    #[cfg(test)]
    handle_metadata_stamps: std::sync::atomic::AtomicUsize,
    /// Test-only proxy for the same reopen on the resume-completion path.
    /// Incremented immediately before each retained-handle stamp attempt in
    /// [`FsTransferSink::finalize_resumed_file`], so its guard can pin that
    /// the truncation descriptor — not a fresh by-path open — carried the
    /// metadata tail.
    #[cfg(test)]
    resumed_handle_metadata_stamps: std::sync::atomic::AtomicUsize,
}

impl FsTransferSink {
    pub fn new(src_root: PathBuf, dst_root: PathBuf, config: FsSinkConfig) -> Self {
        // Best-effort canonical root capture. We don't fail
        // construction if canonicalize fails (e.g. dst_root is a
        // not-yet-created path under a deeply unusual filesystem) —
        // instead we leave canonical_dst_root as None and the
        // per-write check degrades to lexical-only with a warn.
        // R46-F3: in the common case (dst_root or its ancestor
        // exists) this captures the canonical form needed for
        // symlink-escape rejection.
        let canonical_dst_root = crate::path_safety::canonical_dest_root(&dst_root).ok();
        // cr-ecm37-1: held now, for the transfer's life, with the name the
        // transfer gave it.
        let within = crate::path_safety::canonical_ancestor_and_tail(&dst_root)
            .ok()
            .map(|(canonical, tail)| {
                Arc::new(
                    crate::copy::Within::hold(canonical)
                        .named(dst_root.clone(), tail.iter().collect::<PathBuf>()),
                )
            });
        // TREE_FIDELITY D3 (`tf-5e`): the local copy's own reader of the
        // source holds it as the operand was typed, as the walk's does — a
        // source that is one file, typed as itself, is read by its name in
        // the directory that holds it and never through a link come there.
        let source = (!src_root.as_os_str().is_empty()).then(|| {
            Arc::new(crate::rooted::SourceRoot::hold_as_typed(
                &src_root,
                crate::rooted::RootLink::as_typed(&src_root),
            ))
        });
        let containment = Arc::new(containment_for(within.as_deref()));
        Self {
            src_root,
            dst_root,
            canonical_dst_root,
            within,
            source,
            config,
            byte_progress: None,
            small_file_probe: None,
            failed_resume_reasons: std::sync::Mutex::new(std::collections::HashMap::new()),
            resume_clashes: std::sync::Mutex::new(std::collections::HashMap::new()),
            resume_held: std::sync::Mutex::new(std::collections::HashSet::new()),
            resume_baselines: std::sync::Mutex::new(std::collections::HashMap::new()),
            resume_files: std::sync::Mutex::new(std::collections::HashMap::new()),
            resume_written: std::sync::Mutex::new(std::collections::HashSet::new()),
            ready_parents: std::sync::Mutex::new(std::collections::HashMap::new()),
            containment,
            links_made: std::sync::atomic::AtomicU64::new(0),
            links_refused: std::sync::Mutex::new(std::collections::HashSet::new()),
            #[cfg(test)]
            parent_create_attempts: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            handle_metadata_stamps: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            resumed_handle_metadata_stamps: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Attach a byte-level progress sink. When set,
    /// `write_file_stream` reports every chunk the data plane
    /// writes against this sink. Used by the daemon side of
    /// remote→remote transfers so `GetState.active[].bytes_completed`
    /// tracks live progress; CLI-side callers omit it.
    pub fn with_byte_progress(mut self, sink: ByteProgressSink) -> Self {
        self.byte_progress = Some(sink);
        self
    }

    /// TREE_FIDELITY D12 (slice 2): write beneath `within` — the root a
    /// daemon's resolver reached and held where it judged it
    /// ([`crate::copy::Within::reach_within`]) — never beneath what the
    /// destination's path names now; its checks judge against the same
    /// root.
    pub(crate) fn with_held_root(mut self, within: Arc<crate::copy::Within>) -> Self {
        self.canonical_dst_root = Some(within.path().to_path_buf());
        // diff-resolve-uncached: what its checks may believe turns on what
        // this root holds.
        self.containment = Arc::new(containment_for(Some(&within)));
        self.within = Some(within);
        self
    }

    /// Test seam (diff-resolve-uncached): this sink with nothing held — its
    /// writes by their paths and its checks sf-3d's, as off Unix.
    #[cfg(all(test, unix))]
    pub(crate) fn with_nothing_held(mut self) -> Self {
        let within = crate::path_safety::canonical_ancestor_and_tail(&self.dst_root)
            .ok()
            .map(|(canonical, tail)| {
                Arc::new(
                    crate::copy::Within::unheld(canonical)
                        .named(self.dst_root.clone(), tail.iter().collect::<PathBuf>()),
                )
            });
        self.containment = Arc::new(containment_for(within.as_deref()));
        self.within = within;
        self
    }

    pub(crate) fn with_small_file_probe(mut self, probe: Option<BoundSmallFileProbe>) -> Self {
        self.small_file_probe = probe;
        self
    }

    /// R46-F3: lexical resolve + canonical containment check in one
    /// call. Used by every per-entry write site on this sink so a
    /// peer-controlled relative path can't escape the destination
    /// root via a pre-existing symlink. Falls back to lexical-only
    /// (with a warn) if `canonical_dst_root` was None at
    /// construction time — that path remains exposed but is
    /// extremely unusual in practice.
    /// sf-3d: the containment check runs through the session cache, which
    /// amortizes the canonicalization walk across files sharing a parent
    /// without weakening any refusal (see [`ContainedPathCache`]).
    ///
    /// [`ContainedPathCache`]: crate::path_safety::ContainedPathCache
    /// [`Self::resolve_destination`] for a wire name that may carry raw
    /// bytes (contract v7, D-F): the bytes name the target when present.
    async fn resolve_destination_named(
        &self,
        wire_path: &str,
        raw: Option<&[u8]>,
    ) -> Result<PathBuf> {
        match self.canonical_dst_root.as_ref() {
            Some(canonical) => {
                self.containment
                    .safe_join_contained_named(canonical, &self.dst_root, wire_path, raw)
                    .await
            }
            None => {
                log::warn!(
                    "FsTransferSink at '{}' has no canonical root; \
                     receive falls back to lexical-only path check \
                     (R46-F3 escape protection unavailable)",
                    self.dst_root.display()
                );
                crate::path_safety::safe_join_named(&self.dst_root, wire_path, raw)
            }
        }
    }

    /// cr-ecm24-8: a resume record for `name` has closed — failed, or
    /// completed: what was noted for it goes, its hold's mark with its
    /// handle and its baseline. They stayed to the session's end.
    fn forget_record(&self, name: &EntryName) {
        self.resume_held
            .lock()
            .expect("resume-held lock poisoned")
            .remove(name);
    }

    #[cfg(test)]
    fn baselines_noted(&self) -> usize {
        self.resume_baselines
            .lock()
            .expect("resume-baselines lock poisoned")
            .len()
    }

    #[cfg(all(test, unix))]
    fn records_noted(&self) -> usize {
        self.resume_held
            .lock()
            .expect("resume-held lock poisoned")
            .len()
    }

    /// Hold the first resume-block failure for `relative_path`. Nothing
    /// is reported yet: a resumed file fails once, at its completion
    /// record, so several failed blocks of one file cannot inflate the
    /// failure count.
    fn hold_resume_block_failure(&self, name: &EntryName, error: &eyre::Report) {
        let mut held = self
            .failed_resume_reasons
            .lock()
            .expect("failed-resume-reasons lock poisoned");
        if held.contains_key(name) {
            return;
        }
        held.insert(name.clone(), (format!("{error:#}"), leaves_in_place(error)));
        // TRANSFER_RULINGS T2: and a clash, as what it is, for the record
        // that names the failure.
        if let Some(clash) = crate::claims::same_file_of(error) {
            self.resume_clashes
                .lock()
                .expect("resume-clashes lock poisoned")
                .insert(name.clone(), clash.clone());
        }
    }

    /// TRANSFER_RULINGS T2: the clash held for `relative_path`'s resume, if
    /// its held failure is one.
    fn take_resume_clash(&self, name: &EntryName) -> Option<crate::claims::SameFile> {
        self.resume_clashes
            .lock()
            .expect("resume-clashes lock poisoned")
            .remove(name)
    }

    /// Take the held resume-block failure for `relative_path`, if any: its
    /// reason, and whether it left this run's copy in place.
    fn take_resume_block_failure(&self, name: &EntryName) -> Option<(String, bool)> {
        self.failed_resume_reasons
            .lock()
            .expect("failed-resume-reasons lock poisoned")
            .remove(name)
    }

    /// cr-ecm20-2: whether a failure is held for `relative_path`'s resume.
    fn resume_failed(&self, name: &EntryName) -> bool {
        self.failed_resume_reasons
            .lock()
            .expect("failed-resume-reasons lock poisoned")
            .contains_key(name)
    }

    async fn create_parent_directory(&self, parent: &Path) -> Result<()> {
        #[cfg(test)]
        self.parent_create_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // cr-ecm37-1: beneath the root this transfer holds.
        let within = self.within.clone();
        let directory = parent.to_path_buf();
        tokio::task::spawn_blocking(move || {
            crate::copy::create_dirs_within(&directory, within.as_deref())
        })
        .await
        .map_err(|joined| eyre::eyre!("creating directory {}: {joined}", parent.display()))?
        // Mend 4: said as what happened, by its type.
        .map_err(|error| {
            eyre::Report::new(
                crate::remote::transfer::faulted_path::DestinationNotMade::new(parent, error),
            )
        })
    }

    fn parent_readiness(&self, parent: &Path) -> Arc<tokio::sync::OnceCell<()>> {
        Arc::clone(
            self.ready_parents
                .lock()
                .expect("ready-parents lock poisoned")
                .entry(parent.to_path_buf())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
        )
    }

    /// Remove only the readiness generation this caller observed. Another
    /// worker may already have invalidated a stale generation and installed
    /// a successful replacement; a late failure must not evict that one.
    fn invalidate_parent_readiness(
        &self,
        parent: &Path,
        observed: &Arc<tokio::sync::OnceCell<()>>,
    ) {
        let mut ready_parents = self
            .ready_parents
            .lock()
            .expect("ready-parents lock poisoned");
        if ready_parents
            .get(parent)
            .is_some_and(|current| Arc::ptr_eq(current, observed))
        {
            ready_parents.remove(parent);
        }
    }

    async fn ensure_parent_ready(&self, parent: &Path) -> Result<Arc<tokio::sync::OnceCell<()>>> {
        let readiness = self.parent_readiness(parent);
        if let Err(error) = readiness
            .get_or_try_init(|| self.create_parent_directory(parent))
            .await
        {
            self.invalidate_parent_readiness(parent, &readiness);
            return Err(error);
        }
        Ok(readiness)
    }

    async fn create_stream_destination(
        &self,
        dst: &Path,
        source_size: u64,
        windows_metadata: Option<&crate::generated::WindowsFileMetadata>,
        claim: crate::claims::Claimer,
    ) -> Result<Made> {
        let parent_readiness = match dst.parent() {
            Some(parent) => Some((parent, self.ensure_parent_ready(parent).await?)),
            None => None,
        };

        // cr-ecm14-2: a run that keeps what exists creates, or fails —
        // and (cr-ecm15-1) touches nothing of what stands at the name
        // before the name is its own. TRANSFER_RULINGS T2 (a later retry):
        // so does a retry of an entry whose place its diff found empty.
        let new_only = self.config.ignore_existing || claim.must_make();
        // resume-linked-dest-writers: under `--resume` a destination with a
        // second name is replaced, not written through.
        let resume = self.config.resume;
        if let Err(error) = prepare_to_write(dst, windows_metadata, new_only) {
            if let Some((parent, readiness)) = &parent_readiness {
                self.invalidate_parent_readiness(parent, readiness);
            }
            return Err(error);
        }

        // cr-ecm18-1: the file is made, and which file it is noted, in ONE
        // blocking step, which hands it back as a [`Made`]: unclaimed — the
        // record that asked for it cancelled while it was being made — it
        // removes itself. It was made by an open that, cancelled, made the
        // file all the same and gave it to nobody.
        let create = || {
            let dst = dst.to_path_buf();
            let within = self.within.clone();
            let claim = claim.clone();
            async move {
                tokio::task::spawn_blocking(move || -> std::io::Result<Made> {
                    let file = create_to_write(&dst, new_only, resume, within.as_deref(), &claim)?;
                    let identity = file
                        .metadata()
                        .ok()
                        .as_ref()
                        .and_then(file_identity)
                        .filter(|_| !as_a_system_that_says_no_files_identity(&dst));
                    let made = Made {
                        file: Some(file),
                        dst,
                        within,
                        identity,
                        source_size,
                        claim,
                    };
                    while_a_file_is_made(&made.dst);
                    Ok(made)
                })
                .await
                .map_err(std::io::Error::other)?
            }
        };
        match create().await {
            Ok(file) => Ok(file),
            Err(error) => {
                if let Some((parent, readiness)) = &parent_readiness {
                    self.invalidate_parent_readiness(parent, readiness);
                    if error.kind() == std::io::ErrorKind::NotFound {
                        self.ensure_parent_ready(parent).await?;
                        prepare_to_write(dst, windows_metadata, new_only)?;
                        return create()
                            .await
                            .map_err(|error| creation_failed(dst, error, new_only));
                    }
                }
                Err(creation_failed(dst, error, new_only))
            }
        }
    }

    /// Resume protocol: finalize a resumed file by truncating to
    /// `total_size`, then stamp mtime + perms from the wire. The mtime
    /// stamp is what makes the "mtime touched, content identical" mirror
    /// case correct — block-hash compare sends zero blocks, but
    /// BLOCK_COMPLETE still updates the dest mtime to match the source.
    ///
    /// sf-3d second cut: the truncation descriptor is retained through the
    /// metadata tail instead of being dropped and the destination reopened
    /// by path — the sf-3c treatment
    /// (`docs/bench/sf3a-per-file-cost-2026-08-13/README.md` candidate 2)
    /// applied to the path sf-3c explicitly left out of its scope.
    async fn finalize_resumed_file(
        &self,
        dst: &Path,
        total_size: u64,
        mtime_seconds: i64,
        permissions: u32,
        windows_metadata: Option<crate::generated::WindowsFileMetadata>,
        held: Option<HeldPartial>,
        wrote: bool,
    ) -> Result<SinkOutcome> {
        crate::windows_metadata::prepare_destination(dst, windows_metadata.as_ref())?;
        // cr-ecm20-1, cr-ecm21-4: the file the hold holds, and no other, is
        // cut to the source's size and stamped — through its handle: a file
        // put at the name since would be reported complete with bytes it
        // never had.
        let (file, held) = match held {
            Some(held) => (tokio::fs::File::from_std(held.file), held.identity),
            None => (
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(dst)
                    .await
                    .with_context(|| format!("opening {} for truncation", dst.display()))?,
                None,
            ),
        };
        // TRANSFER_RULINGS T3, a resume's flush: the blocks this record
        // wrote are on disk before the file is cut to its length and
        // stamped. They went into blocks and holes inside the partial's
        // length — one byte longer than its source while unfinished — and
        // the file is called finished by metadata alone (that byte cut, its
        // time and mode), which a journal can commit before the data pages:
        // after a power cut the file would have its source's length and
        // time, hold old blocks or zeros, and be taken for up to date. (A
        // fresh copy's record is cut to nothing first and grows, so after a
        // power cut it is short and sent again; it is not flushed.) A record
        // that wrote nothing — every block matched — flushes nothing.
        let finalized = async {
            if wrote {
                crate::copy::finish_step(dst, "flush");
                file.sync_all()
                    .await
                    .with_context(|| format!("flushing {} to disk", dst.display()))?;
                crate::remote::instrumentation::record_resume_flush();
            }
            crate::copy::finish_step(dst, "length");
            file.set_len(total_size)
                .await
                .with_context(|| format!("truncating {} to {}", dst.display(), total_size))?;
            Ok::<_, eyre::Report>(())
        }
        .await;
        let std_file = file.into_std().await;
        let stamped = finalized
            .and_then(|()| {
                #[cfg(test)]
                self.resumed_handle_metadata_stamps
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                stamp_resumed_metadata_via_handle(
                    &std_file,
                    dst,
                    mtime_seconds,
                    permissions,
                    windows_metadata.as_ref(),
                )
            })
            // cr-ecm20-1: and it is complete only while it is what the name
            // holds — or what a link there leads to.
            .and_then(|windows_bytes| {
                run_after_claim_hook(dst);
                still_its_own(dst, held, false).map(|()| windows_bytes)
            });
        // cr-win-1: a completion that fails keeps its partial for the next
        // run to resume — never at the source's size, which the truncation
        // above just gave it and every compare would take for finished.
        let windows_bytes = stamped.map_err(|error| {
            let settled = settle_failed_target(
                dst,
                self.within.as_deref(),
                Some(std_file),
                total_size,
                OnFailure::KeepUnfinished { created: false },
                &crate::claims::Claimer::none(),
            );
            with_settle_note(error, settled.note, settled.left)
        })?;
        Ok(SinkOutcome::written(1, windows_bytes))
    }

    #[cfg(test)]
    fn parent_create_attempts(&self) -> usize {
        self.parent_create_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn containment_walks(&self) -> usize {
        self.containment.walks()
    }

    #[cfg(test)]
    fn resumed_handle_metadata_stamps(&self) -> usize {
        self.resumed_handle_metadata_stamps
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    fn handle_metadata_stamps(&self) -> usize {
        self.handle_metadata_stamps
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, unix))]
    fn held_resume_partials(&self) -> usize {
        self.resume_files
            .lock()
            .expect("resume-files lock poisoned")
            .len()
    }
}

#[async_trait]
impl TransferSink for FsTransferSink {
    async fn make_directories(&self, mut directories: Vec<FileHeader>) -> Result<SinkOutcome> {
        let mut outcome = SinkOutcome::default();
        if self.config.dry_run || directories.is_empty() {
            return Ok(outcome);
        }
        // A level at a time, the shallowest first: each directory's parent
        // then stands as it is resolved and made — its containment proved
        // once for all the directories in it, and each made in it by one
        // name (`create_dirs_within`'s common case). The root, the empty
        // name, is the shallowest of all.
        let depth = |header: &FileHeader| {
            let name = crate::entry_name::exact_of_header(header);
            if name.is_empty() {
                0
            } else {
                1 + name.iter().filter(|byte| **byte == b'/').count()
            }
        };
        directories.sort_by_cached_key(depth);
        let mut levels: Vec<(usize, Vec<FileHeader>)> = Vec::new();
        for header in directories {
            let at = depth(&header);
            match levels.last_mut() {
                Some((level_at, level)) if *level_at == at => level.push(header),
                _ => levels.push((at, vec![header])),
            }
        }
        for (_, level) in levels {
            // Each resolved by the one containment chokepoint every write
            // site uses (the diff resolved it so too); one whose place a
            // link out of the destination came to since is that directory's
            // failure.
            let mut places = Vec::with_capacity(level.len());
            for header in level {
                let name = EntryName::of_header(&header);
                match self
                    .resolve_destination_named(
                        &header.relative_path,
                        header.raw_relative_path.as_deref(),
                    )
                    .await
                {
                    Ok(dst) => places.push((name, dst)),
                    Err(error) => outcome.record_directory_failure(
                        name,
                        format!("the directory is not made: {error:#}"),
                    ),
                }
            }
            // cr-ecm37-1, TREE_FIDELITY D5: beneath the root this transfer
            // holds, as a parent is made — never by a path looked up again.
            let within = self.within.clone();
            let made = tokio::task::spawn_blocking(move || {
                places
                    .into_iter()
                    .map(|(name, dst)| {
                        // The tests' moment between the resolution and the
                        // making.
                        #[cfg(unix)]
                        crate::copy::before_a_write_opens(&dst);
                        let made = crate::copy::create_dirs_within(&dst, within.as_deref());
                        (name, made)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|joined| eyre::eyre!("making directories: {joined}"))?;
            for (name, made) in made {
                if let Err(error) = made {
                    outcome.record_directory_failure(name, directory_not_made(&error));
                }
            }
        }
        Ok(outcome)
    }

    async fn make_links(&self, links: Vec<crate::link::LinkToMake>) -> Result<SinkOutcome> {
        let mut outcome = SinkOutcome::default();
        if self.config.dry_run || links.is_empty() {
            return Ok(outcome);
        }
        // Each link's place: the directory that is to hold it resolved by the
        // one containment chokepoint every write site uses — that directory
        // only: what stands at the link's own name is never followed — and
        // the link's own name in it. That directory and those above it are
        // made as a file's parents are, beneath the root held, and counted.
        let mut places = Vec::with_capacity(links.len());
        for crate::link::LinkToMake { header, replacing } in links {
            let name = EntryName::of_header(&header);
            let Some(target) = crate::link::target_of(&header)
                .and_then(|link| crate::link::made_here(link).ok())
                .map(<[u8]>::to_vec)
            else {
                // Refused at intake; nothing of it reaches a sink.
                outcome.record_link_failure(
                    name,
                    crate::generated::LinkFailure::None,
                    "the link is not made: it holds no target this destination makes",
                );
                continue;
            };
            before_a_writer_checks(&self.dst_root, &header.relative_path);
            let (parent_text, parent_raw, own) =
                crate::link::split_name(&header.relative_path, header.raw_relative_path.as_deref());
            // TREE_FIDELITY D3 (`tf-5e`): the empty name — a source that is
            // one link: the destination's root IS the link, made by its own
            // name in the directory that holds it, whose missing directories
            // are made as a root file's are. Taken for a directory to hold a
            // link, the root was made a directory and the link then refused.
            if own.is_empty() {
                if let Some(above) = self.dst_root.parent() {
                    if let Err(error) = self.ensure_parent_ready(above).await {
                        outcome.record_link_failure(
                            name,
                            crate::generated::LinkFailure::None,
                            format!("the link is not made: {error:#}"),
                        );
                        continue;
                    }
                }
                places.push((name, self.dst_root.clone(), target, replacing));
                continue;
            }
            let parent = match self
                .resolve_destination_named(&parent_text, parent_raw.as_deref())
                .await
            {
                Ok(parent) => parent,
                Err(error) => {
                    let words = entry_refused(&self.dst_root, &header.relative_path, &error)
                        .unwrap_or_else(|| format!("the link is not made: {error:#}"));
                    outcome.record_link_failure(name, crate::generated::LinkFailure::None, words);
                    continue;
                }
            };
            if let Err(error) = self.ensure_parent_ready(&parent).await {
                outcome.record_link_failure(
                    name,
                    crate::generated::LinkFailure::None,
                    format!("the link is not made: {error:#}"),
                );
                continue;
            }
            #[cfg(unix)]
            let dst = {
                use std::os::unix::ffi::OsStrExt as _;
                if own.is_empty() {
                    parent.clone()
                } else {
                    parent.join(std::ffi::OsStr::from_bytes(&own))
                }
            };
            #[cfg(not(unix))]
            let dst = parent.join(String::from_utf8_lossy(&own).as_ref());
            places.push((name, dst, target, replacing));
        }
        // TREE_FIDELITY D5: each made in its held parent, never by a path
        // looked up again. A filesystem that makes no links is asked once a
        // run — by the first link the run would make there — and every later
        // one there fails in that kind unasked (`tf-5l`: there, by the held
        // directory's device; elsewhere links are made). D8: each made claimed by what it is,
        // under its own name; one that meets an entry another name of this
        // run holds is that clash, and nothing is made over it.
        //
        // tf-5a mends 2, 3: a filesystem that makes none must say so before
        // any file is removed for a link. So the links are made in this order
        // — those with nothing at their name, then those that replace a link,
        // then those that replace a file — and before EACH file is removed,
        // the filesystem of the directory that holds it is asked what it is
        // (`make_link_within`): one known to make none fails that link alone,
        // nothing removed — a fact of that directory's filesystem, not of the
        // run, for a destination may hold more than one. A file removed and
        // then its link refused as the filesystem's "none" stops the rest, as
        // a refusal at an empty name does.
        places.sort_by_key(|(_, _, _, replacing)| match replacing {
            None => 0,
            Some(crate::link::Replaced { link: true, .. }) => 1,
            Some(_) => 2,
        });
        let within = self.within.clone();
        let claims = self.config.claims.clone();
        // Ledger F105 (`tf-5l`): what is known is a fact of one filesystem —
        // the held parent's device — as the asking before a file is removed
        // already is: a making refused at an empty name on one stops the
        // links on that one, and the rest of the destination gets its links.
        // It was one fact of the run: every later link failed, on every
        // filesystem the destination spans.
        let mut refused_before = self
            .links_refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(claims) = &claims {
            refused_before.extend(claims.links_refused());
        }
        let made = tokio::task::spawn_blocking(move || {
            use crate::link::NotMade;
            let mut refused = refused_before;
            places
                .into_iter()
                .map(|(name, dst, target, replacing)| {
                    let made = crate::copy::make_link_within(
                        &dst,
                        &target,
                        within.as_deref(),
                        replacing,
                        claims.as_deref(),
                        &name,
                        &refused,
                    );
                    let made = match (made, claims.as_deref()) {
                        (Ok(identity), Some(claims)) => {
                            // A link just made is a new entry: no other name
                            // can hold it.
                            let _ = claims.claim(identity, &name);
                            Ok(())
                        }
                        (Ok(_), None) => Ok(()),
                        (Err(NotMade::EmptiedNoLinksHere(error, device)), _) => {
                            refused.insert(device);
                            Err(NotMade::EmptiedNoLinksHere(error, device))
                        }
                        (Err(NotMade::Stands(Some(identity))), Some(claims)) => {
                            match claims.holder(identity) {
                                Some(other) if other != name => {
                                    Err(NotMade::Clash(crate::claims::SameFile {
                                        name: name.clone(),
                                        other,
                                    }))
                                }
                                _ => Err(NotMade::Stands(Some(identity))),
                            }
                        }
                        (Err(NotMade::NoLinksHere(device)), _) => {
                            refused.insert(device);
                            Err(NotMade::NoLinksHere(device))
                        }
                        (Err(not_made), _) => Err(not_made),
                    };
                    (name, made)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|joined| eyre::eyre!("making links: {joined}"))?;
        for (name, made) in made {
            use crate::link::NotMade;
            let none = crate::generated::LinkFailure::None;
            let refused_here = |sink: &Self, device: Option<u64>| {
                sink.links_refused
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(device);
                if let Some(claims) = &sink.config.claims {
                    claims.note_links_refused_on(device);
                }
            };
            match made {
                Ok(()) => {
                    self.links_made
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(NotMade::NoLinksHere(device)) => {
                    refused_here(self, device);
                    let failure = crate::generated::LinkFailure::NotOnThisFilesystem;
                    outcome.record_link_failure(name, failure, crate::link::reason(failure));
                }
                // tf-5a mend 3: that directory's filesystem alone — the run
                // goes on, and asks of the next link's own.
                Err(NotMade::FilesystemMakesNone) => {
                    let failure = crate::generated::LinkFailure::NotOnThisFilesystem;
                    outcome.record_link_failure(name, failure, crate::link::reason(failure));
                }
                Err(NotMade::EmptiedNoLinksHere(error, device)) => {
                    refused_here(self, device);
                    outcome.record_link_failure(
                        name,
                        crate::generated::LinkFailure::NotOnThisFilesystem,
                        format!(
                            "the link is not made: the file at its name was removed to make it, \
                             and this destination's filesystem makes no links ({}); no other \
                             entry was touched",
                            crate::shown::text(&error.to_string())
                        ),
                    );
                }
                Err(NotMade::Clash(clash)) => {
                    outcome.record_clash_as(&clash, crate::generated::ManifestEntryKind::Link)
                }
                Err(NotMade::Stands(_)) => outcome.record_link_failure(
                    name,
                    none,
                    "the link is not made: something came to stand at its name since the \
                     destination was compared, and is not replaced",
                ),
                Err(NotMade::Changed) => outcome.record_link_failure(
                    name,
                    none,
                    "the link is not made: what stands at its name is not what the destination \
                     was compared with, and is not replaced",
                ),
                Err(NotMade::Emptied(error)) => outcome.record_link_failure(
                    name,
                    none,
                    format!(
                        "what stood at its name was removed to make the link, and the link could \
                         not be made: {}; the name is empty, and the next run makes the link there",
                        crate::shown::text(&error.to_string())
                    ),
                ),
                Err(NotMade::Failed(error)) => {
                    outcome.record_link_failure(name, none, link_not_made(&error))
                }
            }
        }
        Ok(outcome)
    }

    fn links_made(&self) -> u64 {
        self.links_made.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn containment(&self) -> Option<Arc<crate::path_safety::ContainedPathCache>> {
        Some(Arc::clone(&self.containment))
    }

    fn directories_made(&self) -> u64 {
        self.within
            .as_ref()
            .map_or(0, |within| within.directories_made())
    }

    fn can_store_raw_names(&self) -> bool {
        crate::raw_name::destination_can_store_raw_names()
    }

    async fn hold_resume_partial(&self, name: &EntryName, total_size: u64) -> Result<()> {
        let relative_path: &str = &name.text;
        if self.config.dry_run
            || !self
                .resume_held
                .lock()
                .expect("resume-held lock poisoned")
                .insert(name.clone())
        {
            return Ok(());
        }
        before_a_writer_checks(&self.dst_root, relative_path);
        let dst = match resolve_resume_destination(
            &self.containment,
            &self.dst_root,
            self.canonical_dst_root.as_deref(),
            relative_path,
            name.raw(),
            "block-hold",
        )
        .await
        {
            Ok(dst) => dst,
            // TREE_FIDELITY slice 2: a link come to its place since the
            // comparison — nothing is held there, and the file fails at its
            // completion record.
            Err(error) => match entry_refused(&self.dst_root, relative_path, &error) {
                Some(words) => {
                    self.hold_resume_block_failure(name, &eyre::Report::msg(words));
                    return Ok(());
                }
                None => return Err(error),
            },
        };
        let baseline = self
            .resume_baselines
            .lock()
            .expect("resume-baselines lock poisoned")
            .remove(name);
        // cr-ecm38-2: from the root this transfer holds.
        let within = self.within.clone();
        let claim =
            crate::claims::Claimer::new(self.config.claims.as_ref(), relative_path, name.raw());
        let held = tokio::task::spawn_blocking(move || {
            hold_partial(&dst, total_size, baseline, within.as_deref(), &claim)
        })
        .await
        .context("sink worker panicked")?;
        match held {
            Ok(Some(file)) => {
                self.resume_files
                    .lock()
                    .expect("resume-files lock poisoned")
                    .insert(name.clone(), file);
            }
            Ok(None) => {}
            // cr-ecm21-5: a volume that refuses writes, or the destination
            // root gone, is no one file's: the session ends, as it does for
            // a block that meets it (cr-pfc2-1). It was held as this file's,
            // and every payload after it was drained into a destination
            // that took none of them.
            Err(error) if !failure_is_containable(&self.dst_root, relative_path, &error) => {
                return Err(error);
            }
            // cr-ecm20-2: a partial that cannot be had safely is not
            // written: its blocks are passed over, and the file fails at
            // its completion record.
            Err(error) => self.hold_resume_block_failure(name, &error),
        }
        Ok(())
    }

    fn note_resume_baseline(&self, name: &EntryName, baseline: ResumeBaseline) {
        self.resume_baselines
            .lock()
            .expect("resume-baselines lock poisoned")
            .insert(name.clone(), baseline);
    }

    /// cr-ecm22-5: a record the source closed failed lets its partial go —
    /// the handle its hold took, and whatever was noted for it — as a
    /// completion does; the partial stays unstamped, one byte longer than
    /// its source. It was kept to the session's end: a descriptor for
    /// every file the source failed.
    ///
    /// cr-ecm34-4: a failure the destination held for the record already —
    /// its partial left in place, say — keeps what it knows: the source's
    /// reason first, the destination's account after it, and its flag.
    async fn fail_resume_record(&self, name: &EntryName, reason: &str) -> Result<SinkOutcome> {
        let relative_path: &str = &name.text;
        let held = self.take_resume_block_failure(name);
        // The source's reason is the file's: a clash held for it goes too.
        let _ = self.take_resume_clash(name);
        // cr-ecm35-4, cr-ecm36-5: what the hold holds — whether this run made
        // it, and which file it is — and what stands at the name as the record
        // closes: the held partial, there still, stays (unstamped, one byte
        // longer than its source, for the next run to resume) when this run
        // made it, or its held failure says it was left; gone from the name,
        // nothing of it is there. Holding nothing, the held failure's own word
        // stands.
        let partial = self
            .resume_files
            .lock()
            .expect("resume-files lock poisoned")
            .get(name)
            .map(|partial| (partial.made, partial.identity));
        //
        // cr-ecm37-3: a destination that cannot be looked at — its
        // directory's search permission taken, say — tells nothing: what
        // stands, and so what was left, is not known (`Err`, with why), and
        // the failure says so. Taken for gone, a partial that stood was
        // reported nothing left, and an `--ignore-existing` retry would keep
        // it as a file the user had put there.
        let stands: std::result::Result<bool, String> = match partial {
            Some((_, Some(identity))) => {
                let looked = match resolve_resume_destination(
                    &self.containment,
                    &self.dst_root,
                    self.canonical_dst_root.as_deref(),
                    relative_path,
                    name.raw(),
                    "block-fail",
                )
                .await
                {
                    Ok(dst) => std::fs::metadata(dst).map_err(eyre::Report::from),
                    Err(unresolved) => Err(unresolved),
                };
                match looked {
                    Ok(found) => Ok(file_identity(&found) == Some(identity)),
                    // Gone, by the error's kind: nothing of it stands.
                    Err(unseen)
                        if unseen
                            .chain()
                            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                            .any(|io| io.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        Ok(false)
                    }
                    Err(unseen) => Err(format!("{unseen:#}")),
                }
            }
            _ => Ok(false),
        };
        self.forget_resume(name);
        let held_left = held.as_ref().is_some_and(|(_, left)| *left);
        let left = match partial {
            Some((made, _)) if made || held_left => stands,
            Some(_) => Ok(false),
            None => Ok(held_left),
        };
        let kept = || {
            format!(
                "{INCOMPLETE_LEFT_IN_PLACE}, one byte longer than the source, for the next run to \
                 resume"
            )
        };
        Ok(match (held, left) {
            (held, Err(unseen)) => {
                let account = match held {
                    Some((held, _)) => format!("{reason}; {held}"),
                    None => reason.to_string(),
                };
                SinkOutcome::failed_unknown(
                    name,
                    format!(
                        "{account}; whether this run's incomplete copy is left in place is not \
                         known: the destination could not be looked at ({unseen})"
                    ),
                )
            }
            (Some((held, _)), Ok(left)) if left && !held_left => {
                SinkOutcome::failed_leaving(name, format!("{reason}; {held}; {}", kept()), true)
            }
            (Some((held, _)), Ok(left)) => {
                SinkOutcome::failed_leaving(name, format!("{reason}; {held}"), left)
            }
            (None, Ok(true)) => {
                SinkOutcome::failed_leaving(name, format!("{reason}; {}", kept()), true)
            }
            (None, Ok(false)) => SinkOutcome::failed(name, reason),
        })
    }

    /// cr-ecm22-5, cr-ecm24-8, cr-ecm25-6: everything noted for a record
    /// that closed — its held handle, its baseline, a failure held for it,
    /// its raw name and its hold's mark.
    fn forget_resume(&self, name: &EntryName) {
        self.resume_files
            .lock()
            .expect("resume-files lock poisoned")
            .remove(name);
        self.resume_baselines
            .lock()
            .expect("resume-baselines lock poisoned")
            .remove(name);
        self.resume_written
            .lock()
            .expect("resume-written lock poisoned")
            .remove(name);
        let _ = self.take_resume_block_failure(name);
        self.forget_record(name);
    }

    async fn write_payload(&self, payload: PreparedPayload) -> Result<SinkOutcome> {
        // Resume payloads need async I/O (file open + seek + write
        // through tokio). Local-source payloads (File / TarShard) stay
        // on a blocking thread so the zero-copy cascade and tar
        // extraction can use std::fs.
        let outcome = match payload {
            PreparedPayload::FileBlock {
                name,
                offset,
                bytes,
            } => {
                let relative_path = name.text.clone();
                // Path safety first and separately: a hostile relative
                // path is a protocol violation, never one file's failure.
                // The block's bytes arrive as a payload rather than an
                // unread wire record, so a contained failure leaves
                // nothing to drain.
                before_a_writer_checks(&self.dst_root, &relative_path);
                let dst = match resolve_resume_destination(
                    &self.containment,
                    &self.dst_root,
                    self.canonical_dst_root.as_deref(),
                    &relative_path,
                    name.raw(),
                    "block-write",
                )
                .await
                {
                    Ok(dst) => dst,
                    // TREE_FIDELITY slice 2: a link come to its place since
                    // the comparison — the file fails once, at its
                    // completion record, and no block is written.
                    Err(error) => match entry_refused(&self.dst_root, &relative_path, &error) {
                        Some(words) => {
                            self.hold_resume_block_failure(&name, &eyre::Report::msg(words));
                            return Ok(SinkOutcome::default());
                        }
                        None => return Err(error),
                    },
                };
                // cr-ecm21-1: a block that carries nothing — a keep-alive —
                // writes nothing and has nothing: the partial is had only
                // for bytes to land in it.
                if bytes.is_empty() {
                    return Ok(SinkOutcome::default());
                }
                // cr-ecm20-2: a partial that could not be had safely, or
                // whose block failed already, is written no more: the file
                // fails once, at its completion record.
                if self.resume_failed(&name) {
                    return Ok(SinkOutcome::default());
                }
                let held = self
                    .resume_files
                    .lock()
                    .expect("resume-files lock poisoned")
                    .get(&name)
                    .map(|held| held.file.try_clone());
                let patched = match held {
                    Some(Ok(file)) => patch_held_block(file, &dst, offset, bytes).await,
                    Some(Err(error)) => Err(eyre::Report::new(error)
                        .wrap_err(format!("holding the resume partial {}", dst.display()))),
                    None => patch_file_block(&dst, offset, bytes).await,
                };
                match patched {
                    Ok(outcome) => {
                        // TRANSFER_RULINGS T3: written to — flushed at its
                        // completion.
                        self.resume_written
                            .lock()
                            .expect("resume-written lock poisoned")
                            .insert(name.clone());
                        outcome
                    }
                    Err(error)
                        if !failure_is_containable(&self.dst_root, &relative_path, &error) =>
                    {
                        // cr-pfc2-1: a block failing because the volume
                        // refuses writes must not be held and reported as
                        // one file's failure at its completion record —
                        // every block of every file fails the same way.
                        return Err(error);
                    }
                    Err(error) => {
                        self.hold_resume_block_failure(&name, &error);
                        SinkOutcome::default()
                    }
                }
            }
            PreparedPayload::FileBlockComplete {
                name,
                total_size,
                mtime_seconds,
                permissions,
                windows_metadata,
            } => {
                let relative_path = name.text.clone();
                before_a_writer_checks(&self.dst_root, &relative_path);
                let dst = match resolve_resume_destination(
                    &self.containment,
                    &self.dst_root,
                    self.canonical_dst_root.as_deref(),
                    &relative_path,
                    name.raw(),
                    "block-complete",
                )
                .await
                {
                    Ok(dst) => dst,
                    // TREE_FIDELITY slice 2: refused at its completion — the
                    // file fails, this once, and what it held is let go
                    // unstamped; nothing is written there or through it.
                    Err(error) => match entry_refused(&self.dst_root, &relative_path, &error) {
                        Some(words) => {
                            self.resume_files
                                .lock()
                                .expect("resume-files lock poisoned")
                                .remove(&name);
                            let _ = self.take_resume_block_failure(&name);
                            let _ = self.take_resume_clash(&name);
                            self.forget_record(&name);
                            return Ok(SinkOutcome::failed(&name, words));
                        }
                        None => return Err(error),
                    },
                };
                // cr-ecm21-1: a completion no block came before — every
                // block matched — has its partial too, by the hashes' word,
                // before it is cut and stamped: it went to the name, and a
                // file put there since was cut and stamped as complete.
                self.hold_resume_partial(&name, total_size).await?;
                let held = self
                    .resume_files
                    .lock()
                    .expect("resume-files lock poisoned")
                    .remove(&name);
                let closed = if let Some(reason) = self.take_resume_block_failure(&name) {
                    // Finalizing here would stamp a stale file as
                    // converged (see `failed_resume_reasons`); the file
                    // fails once, and this is the record that names it.
                    // cr-win-1: the grant held the partial one byte longer
                    // than the source; if it reached the source's size
                    // anyway (recreated after it vanished), mark it — only
                    // its own (cr-ecm20-1), never a file put there since.
                    match held {
                        // cr-ecm21-4: through the handle held — never
                        // whatever stands at the name, which was looked at
                        // and then opened again by it: a file renamed there
                        // between was marked one byte longer.
                        Some(held) => {
                            if held
                                .file
                                .metadata()
                                .is_ok_and(|meta| meta.len() == total_size)
                            {
                                let _ = settle_failed_target(
                                    &dst,
                                    self.within.as_deref(),
                                    Some(held.file),
                                    total_size,
                                    OnFailure::KeepUnfinished { created: false },
                                    &crate::claims::Claimer::none(),
                                );
                            }
                        }
                        // Nothing held where a hold holds the file (Unix):
                        // the hold failed, and nothing there is this run's.
                        None if cfg!(unix) => {}
                        None => {
                            if std::fs::metadata(&dst).is_ok_and(|meta| meta.len() == total_size) {
                                let _ = settle_failed_target(
                                    &dst,
                                    self.within.as_deref(),
                                    None,
                                    total_size,
                                    OnFailure::KeepUnfinished { created: false },
                                    &crate::claims::Claimer::none(),
                                );
                            }
                        }
                    }
                    let (reason, left) = reason;
                    match self.take_resume_clash(&name) {
                        Some(clash) => {
                            let mut outcome = SinkOutcome::default();
                            outcome.record_clash(&clash);
                            outcome
                        }
                        None => SinkOutcome::failed_leaving(&name, reason, left),
                    }
                } else {
                    let wrote = self
                        .resume_written
                        .lock()
                        .expect("resume-written lock poisoned")
                        .remove(&name);
                    match self
                        .finalize_resumed_file(
                            &dst,
                            total_size,
                            mtime_seconds,
                            permissions,
                            windows_metadata,
                            held,
                            wrote,
                        )
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) => per_file_failure(&self.dst_root, &name, error)?,
                    }
                };
                self.forget_record(&name);
                closed
            }
            // otp-7b: the composite resume payload is send-side only
            // (DataPlaneSink); the receive pipeline decodes per-block
            // FileBlock/FileBlockComplete, never this shape.
            PreparedPayload::ResumeFile { .. } => {
                eyre::bail!("FsTransferSink does not consume composite ResumeFile payloads")
            }
            // ssc-4 (D-E, local route): the source could not prepare the
            // file — this sink's own recorded failure, nothing written.
            PreparedPayload::Skipped(failure) => {
                SinkOutcome::failed(failure.name(), failure.reason)
            }
            PreparedPayload::File(_) | PreparedPayload::TarShard { .. } => {
                let src_root = self.src_root.clone();
                let dst_root = self.dst_root.clone();
                let within = self.within.clone();
                let source = self.source.clone();
                let config = self.config.clone();
                // batch-member-walk-uncached: the members' places resolved
                // through this sink's cache, as every other writer's are.
                let containment = Arc::clone(&self.containment);
                let tar_probe = self
                    .small_file_probe
                    .as_ref()
                    .and_then(|probe| match &payload {
                        PreparedPayload::TarShard { headers, .. } => {
                            let shard_id = probe.shard_id(headers);
                            Some((probe.clone(), shard_id, probe.start()))
                        }
                        _ => None,
                    });
                let outcome = tokio::task::spawn_blocking(move || match payload {
                    PreparedPayload::File(header) => write_file_payload(
                        &src_root,
                        source.as_deref(),
                        &dst_root,
                        within.as_deref(),
                        Some(&containment),
                        &header,
                        &config,
                    ),
                    PreparedPayload::TarShard {
                        headers,
                        data,
                        skipped,
                    } => {
                        // ssc-2 (local route): the packer's skipped members
                        // are this sink's failures, recorded before the
                        // packed members are extracted; a fully-skipped
                        // shard extracts nothing.
                        if headers.is_empty() {
                            let mut outcome = SinkOutcome::default();
                            for failure in skipped {
                                outcome.record_failure(failure.name(), failure.reason);
                            }
                            return Ok(outcome);
                        }
                        let worker_started = tar_probe.as_ref().map(|_| std::time::Instant::now());
                        let blocking_pool_wait = tar_probe.as_ref().zip(worker_started).map(
                            |((_, _, queued), worker)| worker.saturating_duration_since(*queued),
                        );
                        let mut outcome = write_tar_shard_payload(
                            &src_root,
                            &dst_root,
                            within.as_deref(),
                            Some(&containment),
                            &headers,
                            &data,
                            &config,
                            tar_probe.as_ref().zip(blocking_pool_wait).map(
                                |((probe, shard_id, queued), wait)| {
                                    (probe, shard_id.as_str(), *queued, wait)
                                },
                            ),
                        )?;
                        // Skipped members join the shard's own outcome via
                        // `record_failure` (identity kept — see the relay
                        // sink's note); `merge` would drop `failed_paths`.
                        for failure in skipped {
                            outcome.record_failure(failure.name(), failure.reason);
                        }
                        Ok(outcome)
                    }
                    _ => unreachable!("outer match guarantees File or TarShard"),
                })
                .await
                .context("sink worker panicked")??;
                outcome
            }
        };
        // c-1b round 2: tar shards and resume blocks land via
        // write_payload, not write_file_stream, so the chunk-
        // granular `receive_stream_double_buffered` hook never
        // fires for them. Report `outcome.bytes_written` here so
        // `GetState.active[].bytes_completed` reflects bytes
        // landed on disk for ALL payload shapes, not just
        // streamed files. Dry-run write paths return
        // `bytes_written: 0` (see `write_file_payload` and
        // `write_tar_shard_payload`'s dry-run early returns), so
        // adding 0 is a no-op for previews — same semantics as
        // `write_file_stream`'s dry-run branch.
        if let Some(bp) = &self.byte_progress {
            bp.report(outcome.bytes_written);
        }
        Ok(outcome)
    }

    /// Open one streamed record on the destination filesystem (contract
    /// v7). The target is created IN PLACE exactly as before (D5,
    /// D-2026-09-29-2: no staging files) and its handle retained through
    /// the record; `commit` flushes and stamps metadata through that same
    /// handle (sf-3c), `abort` drops it and removes the partial, and the
    /// writer's own guard removes the partial if the record is dropped
    /// mid-way (cancellation). This is what makes push and pull receive
    /// symmetric on the FsTransferSink.
    async fn begin_record<'a>(&'a self, header: &FileHeader) -> Result<Box<dyn RecordWriter + 'a>> {
        // R46-F3: lexical resolve + canonical containment check via
        // resolve_destination. Pre-fix this was a bare safe_join,
        // which rejected lexical traversal (`../`) but didn't catch
        // the case where dst_root contained a pre-existing symlink
        // pointing outside (`dst_root/link → /outside`); a peer-
        // controlled relative path `link/file` would then write to
        // `/outside/file`.
        before_a_writer_checks(&self.dst_root, &header.relative_path);
        let raw = header.raw_relative_path.as_deref();
        let dst = match self
            .resolve_destination_named(&header.relative_path, raw)
            .await
        {
            Ok(dst) => dst,
            Err(error) => match entry_refused(&self.dst_root, &header.relative_path, &error) {
                // TREE_FIDELITY slice 2: a link come to its place since the
                // comparison fails this entry alone — its record drained,
                // nothing written there or through it (A16).
                Some(words) => {
                    let shown = crate::path_safety::safe_join_named(
                        &self.dst_root,
                        &header.relative_path,
                        raw,
                    )
                    .with_context(|| {
                        format!("validating receive path {:?}", header.relative_path)
                    })?;
                    return Ok(Box::new(FsRecordWriter::new(
                        self,
                        header.clone(),
                        shown,
                        FsRecordMode::Discard(eyre::Report::msg(words)),
                    )));
                }
                None => {
                    return Err(error.wrap_err(format!(
                        "validating receive path {:?}",
                        header.relative_path
                    )))
                }
            },
        };

        // R58-F4: dry-run must be side-effect-free. The record's bytes
        // are still consumed for protocol-stream alignment, but no
        // parent-mkdir and no file write happen (A18). Pre-fix the
        // parent-mkdir ran before the dry-run check below, so
        // `--dry-run` over a remote transfer would create destination
        // directories.
        if self.config.dry_run {
            return Ok(Box::new(FsRecordWriter::new(
                self,
                header.clone(),
                dst,
                FsRecordMode::DryRun,
            )));
        }

        // Peer-supplied metadata shape is a protocol violation, not one
        // file's failure — checked before any filesystem effect so the
        // fatal class stays above the per-file block below.
        crate::windows_metadata::validate_payload(header.windows_metadata.as_ref())
            .with_context(|| format!("validating Windows metadata for {}", header.relative_path))?;

        // Materializing the destination for this one file: mkdir of its
        // own subpath, readonly/stream preparation, create. Each failure
        // is this file's, but the record's bytes are still on the wire —
        // an undrained record would desync the protocol stream, so the
        // writer returned for a contained failure DISCARDS the body and
        // reports the failure at commit (A16). A fatal class ends the
        // session here; there is no next record to stay aligned with.
        // resume-push-cut-leaves-no-partial: whether this write, ended early,
        // keeps what it wrote for the next `--resume` run — decided as the
        // local route decides it, before the claim goes to the creation.
        let claimer = self.config.claimer(header);
        let keeps_unfinished =
            self.config.resume && !self.config.ignore_existing && !claimer.must_make();
        let prepared = self
            .create_stream_destination(&dst, header.size, header.windows_metadata.as_ref(), claimer)
            .await;
        // cr-ecm18-1: claimed, with nothing awaited between, by the writer
        // whose guard removes what it made — the file it made, by which
        // file it is (cr-ecm17-1: a record cancelled while it noted that
        // left an empty file).
        let mut own = None;
        let mut spare = None;
        let mode = match prepared {
            Ok(made) => {
                let (file, identity) = made.claim();
                own = identity;
                // ci-win-resume-partial: a write that keeps what it wrote holds
                // a second handle to the very file it made, to mark it through
                // when the record is dropped with a write in flight.
                if keeps_unfinished {
                    spare = file.try_clone().ok();
                }
                FsRecordMode::Real {
                    file: Some(tokio::fs::File::from_std(file)),
                }
            }
            Err(error)
                if !failure_is_containable(&self.dst_root, &header.relative_path, &error) =>
            {
                return Err(error);
            }
            Err(error) => FsRecordMode::Discard(error),
        };
        let mut writer = FsRecordWriter::new(self, header.clone(), dst, mode);
        writer.own = own;
        writer.keeps_unfinished = keeps_unfinished;
        writer.spare = spare;
        Ok(Box::new(writer))
    }

    fn root(&self) -> &Path {
        &self.dst_root
    }

    fn held_root(&self) -> Option<Arc<crate::copy::Within>> {
        self.within.clone()
    }
}

/// How one streamed record lands on the filesystem sink.
enum FsRecordMode {
    /// The target was created; bytes go to it through the retained handle.
    Real { file: Option<tokio::fs::File> },
    /// The destination could not be materialised for this one file
    /// (containable): the body is consumed and dropped, the failure is
    /// reported at commit — today's drain-then-contain, kept (A16).
    Discard(eyre::Report),
    /// write-failure-ends-pull: the target was made, and a write into it
    /// failed for this one file (containable — a file-size limit, say,
    /// never a volume out of room): the target was settled then, as every
    /// failed write's is, and the rest of the body is consumed and dropped,
    /// so the stream stays in step; the failure is reported at commit.
    Failed {
        error: eyre::Report,
        settled: Settled,
    },
    /// `--dry-run`: consume and count, touch nothing (R58-F4, A18).
    DryRun,
}

/// The [`RecordWriter`] of [`FsTransferSink`] (contract v7). Owns the
/// in-place target handle for the record's duration and the guard that
/// removes the partial target unless the record is committed.
struct FsRecordWriter<'a> {
    sink: &'a FsTransferSink,
    header: FileHeader,
    dst: PathBuf,
    mode: FsRecordMode,
    written: u64,
    /// Bytes reported to the live byte counter for this record; given
    /// back on abort (pfc-4 byte-lane reconciliation).
    reported: u64,
    /// Cleared by `commit`/`abort`; while set, `Drop` removes the
    /// partial target a real record created (cancellation path — the
    /// receive task is aborted by dropping its future,
    /// `abort_on_drop.rs`, which would otherwise leave a truncated file
    /// that looks finished).
    guard_armed: bool,
    /// cr-ecm18-1: which file this record made, whatever the run: its
    /// target is settled only while that file stands at the name, with or
    /// without the handle — and (cr-ecm16-2, cr-ecm19-2) it lands only
    /// while that file is what the name holds.
    own: Option<(u64, u64)>,
    /// resume-push-cut-leaves-no-partial: a write of a `--resume` session
    /// (not under `--ignore-existing`, nor a retry's that must make its
    /// name) that ends early — the session cancelled, its connection lost,
    /// its source failing the file, a write or the tail failing — keeps
    /// what it wrote in place for the next `--resume` run, marked
    /// unfinished, as the local route keeps it (`OnFailure::KeepUnfinished`)
    /// and as a resumed record's partial is kept. Every other write removes
    /// what it made, as before.
    keeps_unfinished: bool,
    /// ci-win-resume-partial: for a write that keeps what it wrote, a second
    /// handle to the very file it made. A record dropped with a write still
    /// in flight cannot have its own handle back (`Drop` cannot wait for
    /// the write), and where the system says no file's identity (Windows)
    /// the name cannot be shown to hold the file made: the partial is marked
    /// through this one. It was left as the write left it, unmarked.
    spare: Option<std::fs::File>,
}

impl<'a> FsRecordWriter<'a> {
    fn new(sink: &'a FsTransferSink, header: FileHeader, dst: PathBuf, mode: FsRecordMode) -> Self {
        let guard_armed = matches!(mode, FsRecordMode::Real { .. });
        Self {
            sink,
            header,
            dst,
            mode,
            written: 0,
            reported: 0,
            guard_armed,
            own: None,
            keeps_unfinished: false,
            spare: None,
        }
    }

    /// Settle the target of a record that failed after creating it: kept,
    /// marked unfinished, for a write that keeps what it wrote
    /// ([`Self::keeps_unfinished`]); otherwise removed
    /// ([`Self::remove_partial`]).
    fn settle_failed(&mut self) -> Settled {
        if !self.keeps_unfinished {
            return self.remove_partial();
        }
        let handle = match &mut self.mode {
            FsRecordMode::Real { file } => file.take().and_then(|file| file.try_into_std().ok()),
            _ => None,
        };
        // ci-win-resume-partial: a write still in flight keeps the write's own
        // handle; its second handle is the same file.
        let spare = self.spare.take();
        let handle = handle.or(spare);
        // Kept as a resume keeps it: no warning — the failure, where one is
        // reported, says what was left.
        keep_own_partial(
            &self.dst,
            self.sink.within.as_deref(),
            handle,
            self.header.size,
            self.own,
        )
    }

    /// Settle the target of a record that failed after creating it
    /// (cr-win-1): removed, or — when something else holds it — left one
    /// byte longer than the source through this writer's own handle.
    /// Returns the note the failure reason carries when it stays behind.
    fn remove_partial(&mut self) -> Settled {
        let handle = match &mut self.mode {
            FsRecordMode::Real { file } => file.take().and_then(|file| file.try_into_std().ok()),
            _ => None,
        };
        let settled = settle_own_target(
            &self.dst,
            self.sink.within.as_deref(),
            handle,
            self.header.size,
            self.own,
            &self.sink.config.claimer(&self.header),
        );
        if let Some(note) = &settled.note {
            log::warn!("{}: {note}", self.dst.display());
        }
        settled
    }

    fn withdraw_reported(&mut self) {
        if self.reported > 0 {
            if let Some(bp) = &self.sink.byte_progress {
                bp.withdraw(self.reported);
            }
            self.reported = 0;
        }
    }

    /// write-failure-ends-pull: a write into this record's target failed.
    /// A failure that is this one file's ([`failure_is_containable`]: the
    /// destination root stands and its volume takes writes — a full volume
    /// or an exhausted quota is not, and ends the session as before)
    /// becomes the record's: its target is settled now, as every failed
    /// write's is (removed, or left one byte longer than the source where
    /// it cannot be), what was counted for it is given back, and the rest
    /// of the body is drained by the writer's callers. Any other failure
    /// is returned.
    async fn fail_write(&mut self, error: eyre::Report) -> Result<()> {
        if !failure_is_containable(&self.sink.dst_root, &self.header.relative_path, &error) {
            return Err(error);
        }
        // As at `abort`: a write still in flight keeps the file from being
        // handed back as the writer's own handle.
        if let FsRecordMode::Real { file: Some(file) } = &mut self.mode {
            use tokio::io::AsyncWriteExt as _;
            let _ = file.flush().await;
        }
        let settled = self.settle_failed();
        self.withdraw_reported();
        self.guard_armed = false;
        self.mode = FsRecordMode::Failed { error, settled };
        Ok(())
    }
}

impl Drop for FsRecordWriter<'_> {
    fn drop(&mut self) {
        if self.guard_armed {
            self.guard_armed = false;
            self.settle_failed();
            self.withdraw_reported();
        }
    }
}

#[async_trait]
impl RecordWriter for FsRecordWriter<'_> {
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        if let FsRecordMode::Real { file: Some(file) } = &mut self.mode {
            use tokio::io::AsyncWriteExt as _;
            match file.write_all(bytes).await {
                Ok(()) => {
                    if let Some(bp) = &self.sink.byte_progress {
                        bp.report(bytes.len() as u64);
                        self.reported += bytes.len() as u64;
                    }
                }
                // write-failure-ends-pull: this file's failure; the bytes
                // still to come are consumed and dropped.
                Err(error) => {
                    let error = eyre::Report::new(error)
                        .wrap_err(format!("writing {}", self.dst.display()));
                    self.fail_write(error).await?;
                }
            }
        }
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// The overlapped receive path: wire reads and disk writes run as
    /// one double-buffered operation. write-failure-ends-pull: the copy
    /// says which side failed. A read that failed broke the stream, and is
    /// returned; a write that failed for this one file fails the file —
    /// its target settled — and the rest of the body is read and dropped,
    /// so the stream stays in step and the record ends as the source ends
    /// it. A write the volume refused (out of room, read-only) is still
    /// returned, as before.
    async fn write_from(
        &mut self,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<u64> {
        use crate::remote::transfer::data_plane::{
            copy_stream_double_buffered, copy_stream_double_buffered_apart, StreamCopyFailure,
            RECEIVE_CHUNK_SIZE,
        };
        let got = match &mut self.mode {
            FsRecordMode::Real { file: Some(file) } => match copy_stream_double_buffered_apart(
                reader,
                file,
                RECEIVE_CHUNK_SIZE,
                self.sink.byte_progress.as_ref(),
            )
            .await
            {
                Ok(got) => {
                    self.reported += got;
                    got
                }
                Err(StreamCopyFailure::Read(error)) => {
                    return Err(error.wrap_err(format!("writing {}", self.dst.display())));
                }
                Err(StreamCopyFailure::Write {
                    error,
                    consumed,
                    written,
                }) => {
                    self.reported += written;
                    let error = eyre::Report::new(error)
                        .wrap_err("writing received bytes to disk")
                        .wrap_err(format!("writing {}", self.dst.display()));
                    self.fail_write(error).await?;
                    let mut drain = tokio::io::sink();
                    let rest =
                        copy_stream_double_buffered(reader, &mut drain, RECEIVE_CHUNK_SIZE, None)
                            .await
                            .with_context(|| {
                                format!(
                                    "draining {} (record not written)",
                                    self.header.relative_path
                                )
                            })?;
                    consumed + rest
                }
            },
            _ => {
                // Discard / dry-run: consume the body for stream
                // alignment; never feed the live counter (these bytes
                // never hit user disk).
                let mut drain = tokio::io::sink();
                copy_stream_double_buffered(reader, &mut drain, RECEIVE_CHUNK_SIZE, None)
                    .await
                    .with_context(|| {
                        format!(
                            "draining {} (record not written)",
                            self.header.relative_path
                        )
                    })?
            }
        };
        self.written += got;
        Ok(got)
    }

    fn written(&self) -> u64 {
        self.written
    }

    async fn commit(mut self: Box<Self>) -> Result<SinkOutcome> {
        let header = self.header.clone();
        let dst = self.dst.clone();
        let sink = self.sink;
        // cr-ecm18-1: a real record's file stays IN the writer — its guard
        // armed, its handle with it — until nothing more is awaited.
        if !matches!(self.mode, FsRecordMode::Real { .. }) {
            return match std::mem::replace(&mut self.mode, FsRecordMode::DryRun) {
                FsRecordMode::Discard(error) => {
                    self.guard_armed = false;
                    per_file_failure(&sink.dst_root, EntryName::of_header(&header), error)
                }
                // write-failure-ends-pull: the record was read to its end;
                // the write that failed is the file's failure, with what
                // settling its target left.
                FsRecordMode::Failed { error, settled } => {
                    self.guard_armed = false;
                    failed_write_outcome(
                        &sink.dst_root,
                        &header.relative_path,
                        FailedWrite::settled(error, settled),
                    )
                }
                _ => {
                    self.guard_armed = false;
                    Ok(SinkOutcome::written(1, 0))
                }
            };
        }
        if !matches!(self.mode, FsRecordMode::Real { file: Some(_) }) {
            eyre::bail!("record for {} committed twice", header.relative_path);
        }
        if self.written != header.size {
            // The callers enforce the ok-requires-size rule
            // before committing; reaching here is a caller bug,
            // never a file the destination may finalise.
            self.settle_failed();
            self.withdraw_reported();
            self.guard_armed = false;
            eyre::bail!(
                "record for {} committed at {} byte(s), header promised {}",
                header.relative_path,
                self.written,
                header.size
            );
        }
        // From here the record is fully consumed: every failure
        // below concerns exactly this file, and is settled here
        // rather than by the drop guard so its reason can say what
        // stayed behind. cr-win-1: a failed flush or metadata tail
        // no longer leaves the written bytes in place — same size,
        // stamped at the write time, they passed for a finished
        // copy on every later compare.
        //
        // cr-ecm17-1: the guard stays armed through the two awaits
        // below — a record cancelled in them left its file, the
        // guard already off — and is let go only once nothing more
        // is awaited.
        let written = {
            use tokio::io::AsyncWriteExt as _;
            // Flush the tokio File's internal buffer state (does
            // NOT fsync — just ensures user-space buffering is
            // drained before we apply mtime through the retained
            // handle). Without this, set_file_mtime raced deferred
            // writes from tokio's blocking-thread pool.
            //
            // POST_REVIEW_FIXES §1.1: flush failure is a data-loss
            // signal — never swallowed; the record is fully
            // consumed by now, so it is this file's failure.
            let FsRecordMode::Real { file: Some(file) } = &mut self.mode else {
                unreachable!("a real record's file, checked above");
            };
            file.flush()
                .await
                .with_context(|| format!("flushing {}", dst.display()))
        };
        // Intentionally no sync_all: ZFS commits per fsync are
        // multi-second on spinning rust and crater throughput
        // (9.3 → 3.3 Gbps observed). The transfer's durability
        // signal is its END marker plus the OS's own flush;
        // matches rsync's default behavior.

        // Metadata tail, past the last wire byte of the record.
        // sf-3c: on a successful write the descriptor is retained
        // through this tail instead of being dropped and reopened
        // by path — `stamp_streamed_metadata_via_handle` removes
        // the openat+close pair sf-3a measured at one/file. A
        // failed flush has nothing to stamp, so its handle is
        // dropped immediately.
        // After the flush nothing is in flight, so the handle comes
        // back without another await.
        let FsRecordMode::Real { file } = std::mem::replace(&mut self.mode, FsRecordMode::DryRun)
        else {
            unreachable!("a real record's file, checked above");
        };
        let file = file.expect("a real record's file, checked above");
        let std_file = match file.try_into_std() {
            Ok(std_file) => std_file,
            Err(file) => file.into_std().await,
        };
        // The write's own handle is back: its second one is not needed.
        self.spare = None;
        self.guard_armed = false;
        let own = self.own;
        let keeps_unfinished = self.keeps_unfinished;
        let stamped = written
            .and_then(|()| {
                #[cfg(test)]
                sink.handle_metadata_stamps
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                stamp_streamed_metadata_via_handle(&std_file, &dst, &header, &sink.config)
            })
            // cr-ecm16-2, cr-ecm19-2: delivered only if what was
            // written is what stands at the name, in any run. A file
            // moved over it while the record arrived is kept, and this
            // one did not land.
            .and_then(|windows_bytes| {
                still_its_own(&dst, own, sink.config.ignore_existing).map(|()| windows_bytes)
            });
        let stamped = stamped.map_err(|error| {
            // resume-push-cut-leaves-no-partial: a resume's write whose tail
            // fails keeps its partial marked, as a resumed record's does.
            let within = sink.within.as_deref();
            let settled = if keeps_unfinished {
                keep_own_partial(&dst, within, Some(std_file), header.size, own)
            } else {
                let claim = sink.config.claimer(&header);
                settle_own_target(&dst, within, Some(std_file), header.size, own, &claim)
            };
            FailedWrite::settled(error, settled)
        });
        match stamped {
            Ok(windows_bytes) => Ok(SinkOutcome::written(
                1,
                header.size.saturating_add(windows_bytes),
            )),
            Err(error) => {
                // pfc-4 byte-lane reconciliation: the chunk hook
                // already reported this file's payload to the LIVE
                // counter while the outcome below counts zero for
                // a contained failure. Give those bytes back so
                // the live lane never claims work the
                // authoritative summary denies.
                self.withdraw_reported();
                // By the exact name the record was written by: the flag
                // of a partial kept (or removed) is that entry's, not its
                // text's (manifest-key-display-text).
                failed_write_outcome(&sink.dst_root, EntryName::of_header(&header), error)
            }
        }
    }

    async fn abort(mut self: Box<Self>, reason: &str) -> Result<SinkOutcome> {
        let path = EntryName::of_header(&self.header);
        // cr-ecm16-2: a write still in flight keeps the file from being
        // handed back as the writer's own handle, and settling it then
        // cannot say which file it made. Let it finish first.
        if let FsRecordMode::Real { file: Some(file) } = &mut self.mode {
            use tokio::io::AsyncWriteExt as _;
            let _ = file.flush().await;
        }
        let settled = match &self.mode {
            FsRecordMode::Real { .. } => self.settle_failed(),
            // write-failure-ends-pull: its target was settled when the
            // write failed.
            FsRecordMode::Failed { .. } => {
                match std::mem::replace(&mut self.mode, FsRecordMode::DryRun) {
                    FsRecordMode::Failed { settled, .. } => settled,
                    _ => unreachable!("matched as a failed write"),
                }
            }
            // cr-ecm34-4: a discarding writer met its destination's failure
            // already; what that failure left at the destination stays
            // known — its account, and its flag (D-2026-11-24-1).
            FsRecordMode::Discard(error) if leaves_in_place(error) => Settled {
                note: Some(format!("{error:#}")),
                removed: false,
                left: true,
            },
            _ => Settled::default(),
        };
        self.withdraw_reported();
        self.guard_armed = false;
        // The source's reason wins even for a discarding writer: the
        // file did not land, and the source is the end that said why
        // first; what stayed behind is added to it (cr-win-1).
        let mut outcome = match settled.note {
            Some(note) => {
                SinkOutcome::failed_leaving(&path, format!("{reason}; {note}"), settled.left)
            }
            None => SinkOutcome::failed_leaving(&path, reason, settled.left),
        };
        if settled.removed {
            outcome.mark_removed_incomplete(&path);
        }
        Ok(outcome)
    }
}

/// Copy a single file using the zero-copy cascade in `copy::file_copy`.
fn write_file_payload(
    src_root: &Path,
    source: Option<&crate::rooted::SourceRoot>,
    dst_root: &Path,
    within: Option<&crate::copy::Within>,
    // batch-member-walk-uncached: the sink's containment cache, when the
    // check is to be its; `None` walks the place alone.
    containment: Option<&crate::path_safety::ContainedPathCache>,
    header: &FileHeader,
    config: &FsSinkConfig,
) -> Result<SinkOutcome> {
    // TREE_FIDELITY D2: the file read is the entry the walk saw — opened
    // beneath the source root this copy holds, never through a link.
    let read = SourceRead::of(source, header);
    // An empty relative_path means "the root itself" — the enumeration
    // root was a single file (same rule as FsTransferSource::open_file):
    // joining "" can yield a trailing-slash form the OS reads as
    // "descend into", which fails with ENOTDIR on a regular file. The
    // local session route (otp-11) is the first caller to send a
    // file-root File payload through here.
    if header.relative_path.is_empty() {
        return match copy_root_file_payload(src_root, &read, dst_root, within, header, config) {
            Ok(outcome) => Ok(outcome),
            Err(failed) => failed_write_outcome(dst_root, "", failed),
        };
    }
    // Contract v7 (D-F): raw name bytes name the source file when present.
    let src = crate::raw_name::source_path(src_root, header);
    // R47-F1: the FsTransferSink::write_payload arm for
    // PreparedPayload::File hit this helper, which previously
    // joined dst_root + header.relative_path lexically. A peer-
    // controlled `link/file` with a pre-existing `dst/link →
    // /outside` symlink would write outside the destination root.
    // Route through the same canonical-containment chokepoint that
    // write_file_stream uses.
    let raw = header.raw_relative_path.as_deref();
    before_a_writer_checks(dst_root, &header.relative_path);
    let resolved = within
        .map(crate::copy::Within::path)
        .map(|canonical| match containment {
            Some(cache) => cache.safe_join_contained_named_blocking(
                canonical,
                dst_root,
                &header.relative_path,
                raw,
            ),
            None => crate::path_safety::safe_join_contained_named(
                canonical,
                dst_root,
                &header.relative_path,
                raw,
            ),
        });
    let dst = match resolved {
        Some(resolved) => match resolved {
            Ok(dst) => dst,
            // TREE_FIDELITY slice 2: a link come to its place since the
            // comparison fails this entry alone.
            Err(error) => match entry_refused(dst_root, &header.relative_path, &error) {
                Some(words) => return Ok(SinkOutcome::failed(EntryName::of_header(header), words)),
                None => {
                    return Err(error.wrap_err(format!(
                        "validating file payload path {:?}",
                        header.relative_path
                    )))
                }
            },
        },
        None => {
            log::warn!(
                "write_file_payload at '{}' has no canonical root; \
                 falls back to lexical-only path check (R47-F1 \
                 escape protection unavailable)",
                dst_root.display()
            );
            crate::path_safety::safe_join_named(dst_root, &header.relative_path, raw).with_context(
                || format!("validating file payload path {:?}", header.relative_path),
            )?
        }
    };

    // Past the containment check every remaining failure — this file's
    // own parent mkdir, the source read, the copy, its named streams and
    // its attributes — belongs to exactly this file.
    match copy_resolved_file_payload(&src, &read, &dst, header, config, within) {
        Ok(outcome) => Ok(outcome),
        Err(failed) if is_unrepresentable_name_failure(&failed.error) => Ok(SinkOutcome::failed(
            EntryName::of_header(header),
            crate::raw_name::DESTINATION_CANNOT_STORE_REASON.to_string(),
        )),
        Err(failed) => failed_write_outcome(dst_root, EntryName::of_header(header), failed),
    }
}

/// Contract v7 (D-F) per-file backstop: the destination filesystem
/// refused the bytes of the name itself (`EILSEQ`/`EINVAL` on create), so
/// the file is reported with the intake reason rather than a raw errno.
fn is_unrepresentable_name_failure(error: &eyre::Report) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(crate::raw_name::is_unrepresentable_name_error)
}

/// The file-root identity case of [`write_file_payload`]: `src_root`
/// IS the file and `dst_root` IS the exact target path, so there is
/// nothing to join and nothing to containment-check — the configured
/// root cannot escape itself.
///
/// TREE_FIDELITY D9 (slice 4, `tf-4e`): written beneath `within`, the root
/// the transfer holds — the deepest part of `dst_root` that stands — as a
/// daemon's destination writes its one file: the directories above the
/// file that are not there are made beneath it, and counted
/// ([`crate::copy::Within::directories_made`]). Written with none, by its
/// path, they were made by their path and counted nowhere.
fn copy_root_file_payload(
    src_root: &Path,
    read: &SourceRead<'_>,
    dst_root: &Path,
    within: Option<&crate::copy::Within>,
    header: &FileHeader,
    config: &FsSinkConfig,
) -> std::result::Result<SinkOutcome, FailedWrite> {
    copy_resolved_file_payload(src_root, read, dst_root, header, config, within)
}

/// TREE_FIDELITY D2: how a local copy opens the file it reads — beneath the
/// source root it holds, never through a link; by its path only where no
/// root is held (a sink made with no source root).
struct SourceRead<'a> {
    source: Option<&'a crate::rooted::SourceRoot>,
    relative: PathBuf,
}

impl<'a> SourceRead<'a> {
    fn of(source: Option<&'a crate::rooted::SourceRoot>, header: &FileHeader) -> Self {
        Self {
            source,
            relative: crate::rooted::SourceRoot::relative_of(header),
        }
    }

    fn open(&self, src: &Path) -> std::io::Result<std::fs::File> {
        match self.source {
            Some(source) => source.open_regular(&self.relative),
            None => crate::copy::open_regular(src),
        }
    }
}

/// Test seam (ssc-4, A12): runs after the local copy opened its source
/// handle and validated its length, before any byte is copied — the
/// window in which a test replaces or grows the source. Keyed by path
/// prefix so parallel tests never see each other's hook. Production
/// never sets it.
#[cfg(test)]
pub(super) type AfterSourceOpenHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(test)]
pub(super) static AFTER_SOURCE_OPEN_HOOKS: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_after_source_open_hook(src: &Path) {
    let hooks: Vec<AfterSourceOpenHook> = AFTER_SOURCE_OPEN_HOOKS
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(prefix, _)| src.starts_with(prefix))
                .map(|(_, h)| Arc::clone(h))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook(src);
    }
}

#[cfg(not(test))]
#[inline]
fn run_after_source_open_hook(_src: &Path) {}

/// Test seam (cr-ssc4-2): runs right after the local copy wrote its
/// bytes and before the post-copy validation — an `Err` stands in for a
/// source-side I/O failure that a real filesystem cannot be made to
/// produce deterministically mid-copy. Prefix-keyed like the
/// after-source-open hook. Production never sets it.
#[cfg(test)]
pub(super) type AfterCopyFaultHook = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;
#[cfg(test)]
pub(super) static AFTER_COPY_FAULT_HOOKS: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterCopyFaultHook)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_after_copy_fault_hook(dst: &Path) -> std::io::Result<()> {
    let hooks: Vec<AfterCopyFaultHook> = AFTER_COPY_FAULT_HOOKS
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(prefix, _)| dst.starts_with(prefix))
                .map(|(_, h)| Arc::clone(h))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook(dst)?;
    }
    Ok(())
}

#[cfg(not(test))]
#[inline]
fn run_after_copy_fault_hook(_dst: &Path) -> std::io::Result<()> {
    Ok(())
}

/// cr-win-1: carried in a per-file failure reason when this run left an
/// incomplete copy of the file at the destination (it could not be
/// removed, or it is a resume partial of a file that did not exist
/// before). Under `--ignore-existing` the CLI's retry pass re-sends those
/// paths regardless — the copy there is this run's own, not one the user
/// asked to keep.
pub const INCOMPLETE_LEFT_IN_PLACE: &str = "an incomplete copy was left at the destination";

/// D-2026-11-24-1: the fact that a failure left this run's own incomplete
/// copy at the destination, carried on the failure's error as a typed
/// context — read by its type ([`leaves_in_place`]), never by its words.
/// Its text is what a person reads, and says so in
/// [`INCOMPLETE_LEFT_IN_PLACE`]'s words.
#[derive(Debug)]
pub struct LeftInPlace(pub String);

impl std::fmt::Display for LeftInPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftInPlace {}

/// Whether `error` carries [`LeftInPlace`] — as a context anywhere in its
/// chain, or inside an I/O error it was made from.
pub fn leaves_in_place(error: &eyre::Report) -> bool {
    error.downcast_ref::<LeftInPlace>().is_some()
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .is_some_and(|inner| inner.is::<LeftInPlace>())
        })
}

/// cr-ecm13-1: what a retry under `--ignore-existing` says of a path at
/// which the run had left its own incomplete copy, when a file stands
/// there. It may be that copy, and it may be a file put there since; the
/// option keeps a file that is there, and nothing a retry can look at
/// tells the two apart for certain — a mark on the copy (cr-ecm12-2) was
/// carried to another file with its modification time.
///
/// cr-ecm13-4: said in the words of [`INCOMPLETE_LEFT_IN_PLACE`], which is
/// how every record of a failure is read for "this run left its own copy
/// here" — the session's exact sets, a job's record, its log. A retry is a
/// run of its own with a record of its own, and that record forgot the
/// path was one of these: the retry after it sent the path as any other,
/// `--ignore-existing` kept the file as any other, and the failure was
/// cleared with the incomplete copy still in place.
/// cr-ecm14-2: why a write under `--ignore-existing` did not happen —
/// its name was free when the run looked, and is taken now.
pub const THE_NAME_IS_TAKEN: &str = "something stands at the destination that was not there \
     when this run looked: --ignore-existing keeps it";

/// Create `dst` to write it. With `new_only` — a run that keeps what
/// exists — by a creation that FAILS if the name is taken by anything: a
/// file, a directory, a link to nothing (which a plain creation writes
/// THROUGH, making what it names). Whatever is there is then not this
/// run's to touch.
///
/// cr-ecm36-1: within the destination's root, `within` — made or opened
/// beneath it, and a link at the name to nothing made only within it.
///
/// resume-linked-dest-writers (D-2026-11-23-1): with `resume`, a run that may
/// write what exists does not write through a destination with a second name:
/// it is replaced by a fresh file, and the other name keeps its bytes — the
/// one rule every writer under `--resume` holds to, small files written
/// together from one batch and a destination of no length among them.
///
/// TRANSFER_RULINGS T2: what is opened, or made, is claimed under `claim`'s
/// name before anything of it is changed; a file another name holds is the
/// clash, and is left as it is. A name a run that keeps what exists finds
/// taken by a file this run vouched for under another name is that clash
/// too, not a file passed over.
fn create_to_write(
    dst: &Path,
    new_only: bool,
    resume: bool,
    within: Option<&crate::copy::Within>,
    claim: &crate::claims::Claimer,
) -> std::io::Result<std::fs::File> {
    if !new_only {
        // cr-ecm31-4: without waiting on a FIFO, and only a regular file.
        return crate::copy::create_regular_claimed(dst, within, resume, claim);
    }
    #[cfg(unix)]
    let made = crate::copy::open_to_write(dst, within, true);
    #[cfg(not(unix))]
    let made = {
        let _ = within;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
    };
    match made {
        Ok(file) => {
            // Made by this write — claimed by it, unless another name's
            // writer opened it first, whose it then is.
            file.metadata()
                .and_then(|found| claim.claim_looked(&found))?;
            Ok(file)
        }
        Err(taken) if taken.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Ok(found) = std::fs::metadata(dst) {
                claim.check(crate::claims::identity_of(&found))?;
            }
            // TRANSFER_RULINGS T2 (a later retry): a place found empty is
            // made only if nothing has come to it since; something did.
            if claim.must_make() {
                return Err(std::io::Error::other(crate::claims::PlaceRefused {
                    name: claim.name().clone(),
                    why: crate::claims::PlaceRefusal::CameSince,
                }));
            }
            Err(taken)
        }
        Err(error) => Err(error),
    }
}

/// Ready `dst` to be written (`windows_metadata::prepare_destination`) —
/// but with `new_only`, touch nothing of what stands there (cr-ecm15-1):
/// it is this run's only once the run has made it.
fn prepare_to_write(
    dst: &Path,
    metadata: Option<&crate::generated::WindowsFileMetadata>,
    new_only: bool,
) -> Result<()> {
    if new_only {
        crate::windows_metadata::prepare_new_destination(dst, metadata)
    } else {
        crate::windows_metadata::prepare_destination(dst, metadata)
    }
}

/// Which file a record of one describes, where the system says so in the
/// record itself (Unix: its device and its number there); `None` elsewhere.
fn file_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Which file stands at `path` now — itself, a link being a link.
fn identity_at(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .as_ref()
        .and_then(file_identity)
}

/// TREE_FIDELITY slice 2: where a failed write's target is settled — on
/// Unix, with a root, the directory that holds it, reached beneath the root
/// and held, and its name there; else (no root, or off Unix) its path. A
/// name whose directory can no longer be reached beneath the root — a
/// directory on the way become a link out — is looked at and removed by
/// nothing: nothing of this write's is there to reach.
enum HeldName {
    ByPath,
    #[cfg(unix)]
    Held(crate::copy::Resolved),
    #[cfg(unix)]
    Unreachable(std::io::ErrorKind),
}

impl HeldName {
    fn of(dst: &Path, within: Option<&crate::copy::Within>) -> Self {
        #[cfg(unix)]
        match within.and_then(|within| crate::copy::resolve_beneath(within, dst, false)) {
            Some(Ok(held)) => return Self::Held(held),
            Some(Err(error)) => return Self::Unreachable(error.kind()),
            None => {}
        }
        let _ = (dst, within);
        Self::ByPath
    }

    /// Which file stands at the name — itself, a link being a link.
    fn identity(&self, dst: &Path) -> Option<(u64, u64)> {
        match self {
            Self::ByPath => identity_at(dst),
            #[cfg(unix)]
            Self::Held(held) => held.look().ok().flatten().map(|entry| entry.identity),
            #[cfg(unix)]
            Self::Unreachable(_) => None,
        }
    }

    /// Which file the name leads to, through a link standing there.
    fn followed(&self, dst: &Path) -> Option<(u64, u64)> {
        match self {
            Self::ByPath => std::fs::metadata(dst).ok().as_ref().and_then(file_identity),
            #[cfg(unix)]
            Self::Held(held) => held.identity_followed(),
            #[cfg(unix)]
            Self::Unreachable(_) => None,
        }
    }

    /// ci-claim-outlives-file: which file stands at the name — a link being a
    /// link — and how many names it has, from one look, where the system
    /// says.
    fn names(&self, dst: &Path) -> Option<((u64, u64), u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            match self {
                Self::ByPath => std::fs::symlink_metadata(dst)
                    .ok()
                    .and_then(|found| Some((file_identity(&found)?, found.nlink()))),
                Self::Held(held) => held
                    .look()
                    .ok()
                    .flatten()
                    .map(|entry| (entry.identity, entry.links)),
                Self::Unreachable(_) => None,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = dst;
            None
        }
    }

    /// What stands at the name removed — gone already, nothing.
    fn remove(&self, dst: &Path) -> std::io::Result<()> {
        match self {
            Self::ByPath => match std::fs::remove_file(dst) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
            #[cfg(unix)]
            Self::Held(held) => held.unlink(),
            #[cfg(unix)]
            Self::Unreachable(kind) => Err(std::io::Error::from(*kind)),
        }
    }

    /// The file at the name opened to be marked unfinished — beneath the
    /// root, as every write is.
    fn open_to_mark(
        &self,
        dst: &Path,
        within: Option<&crate::copy::Within>,
    ) -> std::io::Result<std::fs::File> {
        match self {
            Self::ByPath => {
                let _ = within;
                std::fs::OpenOptions::new().write(true).open(dst)
            }
            #[cfg(unix)]
            Self::Held(_) => crate::copy::open_to_write(dst, within, false),
            #[cfg(unix)]
            Self::Unreachable(kind) => Err(std::io::Error::from(*kind)),
        }
    }
}

/// cr-ecm16-2, cr-ecm19-2: what this write wrote still stands at `dst` —
/// the file it made, `own` — or nothing says which file it made. Another
/// file there now is somebody's: the write has not landed. In a run that
/// keeps what exists ([`THE_NAME_IS_TAKEN`]) the name must be that file
/// itself; in any other, whose open follows a link standing at the name,
/// it may be a link that leads to it ([`REPLACED_WHILE_WRITTEN`]
/// otherwise). Only a run that kept what exists asked: a file moved over
/// the name while a record of any other run was arriving was reported
/// written, and a move took that report as its source delivered.
fn still_its_own(dst: &Path, own: Option<(u64, u64)>, new_only: bool) -> Result<()> {
    let Some(own) = own else {
        return Ok(());
    };
    if identity_at(dst) == Some(own) {
        return Ok(());
    }
    if new_only {
        eyre::bail!(THE_NAME_IS_TAKEN);
    }
    if std::fs::metadata(dst).ok().as_ref().and_then(file_identity) == Some(own) {
        return Ok(());
    }
    eyre::bail!(REPLACED_WHILE_WRITTEN);
}

/// cr-ecm19-2: why a write by a run that does not keep what exists did
/// not land — another file was put at its name while it was written.
pub const REPLACED_WHILE_WRITTEN: &str = "another file was put at the destination while this \
     one was being written there: it is left as it is, and this copy did not land";

/// [`settle_failed_target`] for a write that made `dst` (cr-ecm16-2): the
/// target is settled only while the file it made stands there. Another
/// file there now is somebody's, and is left alone; nothing of this
/// write's is at the name.
fn settle_own_target(
    dst: &Path,
    within: Option<&crate::copy::Within>,
    handle: Option<std::fs::File>,
    source_size: u64,
    made: Option<(u64, u64)>,
    claim: &crate::claims::Claimer,
) -> Settled {
    // cr-ecm18-1: by the file noted, when the handle is gone — the same
    // three cases as with it (cr-ecm17-2: a link to it is reported left).
    settle_failed_target_known(
        dst,
        within,
        handle,
        source_size,
        OnFailure::Remove,
        made,
        claim,
    )
}

/// resume-push-cut-leaves-no-partial: [`settle_own_target`] for a write
/// that keeps what it wrote: the partial is left in place for the next
/// `--resume` run, marked unfinished — one byte longer than its source, so
/// no comparison takes it for a finished copy, and private to its owner
/// again — through the write's own handle, as the local route keeps one
/// (`OnFailure::KeepUnfinished`). Only the file this write made is kept
/// so: one put at the name since is somebody's, and is left as it is;
/// with no handle, the name is marked only while it holds the file made.
///
/// TREE_FIDELITY slice 2: with a root, `within`, the name is looked at in
/// the directory that holds it, reached beneath the root and held
/// ([`HeldName`]), and a name with no handle is opened to be marked
/// beneath the root, never by a path looked up again.
fn keep_own_partial(
    dst: &Path,
    within: Option<&crate::copy::Within>,
    handle: Option<std::fs::File>,
    source_size: u64,
    made: Option<(u64, u64)>,
) -> Settled {
    let place = HeldName::of(dst, within);
    let its_own = match made {
        // The name, or a link at it, leads to the file this write made.
        Some(own) => place.identity(dst) == Some(own) || place.followed(dst) == Some(own),
        // Where the system does not say which file is which, the handle
        // is the write's own file, and nothing else is.
        None => handle.is_some(),
    };
    if !its_own {
        return Settled::default();
    }
    // Kept, never removed: its claim stands with it.
    settle_failed_target_known(
        dst,
        within,
        handle,
        source_size,
        OnFailure::KeepUnfinished { created: true },
        made,
        &crate::claims::Claimer::none(),
    )
}

/// cr-ecm18-1: a file a record made, from inside the step that made it,
/// until its writer claims it ([`Self::claim`]). Unclaimed — the record
/// cancelled while it was being made — it is settled as any failed write
/// is: removed while it is the file at its name.
struct Made {
    file: Option<std::fs::File>,
    dst: PathBuf,
    /// The root it was made beneath, to be settled beneath.
    within: Option<Arc<crate::copy::Within>>,
    identity: Option<(u64, u64)>,
    /// cr-ecm19-3: the size of the file the record is: one that cannot be
    /// removed is left one byte longer than THAT, so that no comparison
    /// takes it for a copy. Settled as of no size, a record of one byte
    /// was left as one byte, and skipped by the next run as copied.
    source_size: u64,
    /// ci-claim-outlives-file: what it was claimed with as it was made — a
    /// claim that ends where its removal leaves it no name.
    claim: crate::claims::Claimer,
}

impl Made {
    fn claim(mut self) -> (std::fs::File, Option<(u64, u64)>) {
        let file = self.file.take().expect("a made file is claimed once");
        (file, self.identity)
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = settle_failed_target_known(
                &self.dst,
                self.within.as_deref(),
                Some(file),
                self.source_size,
                OnFailure::Remove,
                self.identity,
                &self.claim,
            );
        }
    }
}

/// Test seam (cr-ecm18-1): runs inside the blocking step that makes a
/// record's file, once it is made and before it is handed back — a seam a
/// test can hold while the record is cancelled. Production never sets it.
#[cfg(test)]
pub(super) static WHILE_A_FILE_IS_MADE_HOOKS: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn while_a_file_is_made(dst: &Path) {
    let hooks: Vec<AfterSourceOpenHook> = WHILE_A_FILE_IS_MADE_HOOKS
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(prefix, _)| dst.starts_with(prefix))
                .map(|(_, h)| Arc::clone(h))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook(dst);
    }
}

#[cfg(not(test))]
#[inline]
fn while_a_file_is_made(_dst: &Path) {}

/// Test seam (ci-win-resume-partial): a record's file made beneath one of
/// these prefixes is made as on a system that says no file's identity
/// (Windows: [`file_identity`] is `None` there), so that what a write does
/// without one runs here. Production never sets it.
#[cfg(test)]
pub(super) static NO_FILE_IDENTITY_BENEATH: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn as_a_system_that_says_no_files_identity(_dst: &Path) -> bool {
    #[cfg(test)]
    {
        NO_FILE_IDENTITY_BENEATH
            .lock()
            .is_ok_and(|prefixes| prefixes.iter().any(|prefix| _dst.starts_with(prefix)))
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// cr-ecm16-2: the handle a shard member was written through, kept for
/// its metadata tail where the tail can go through it (Unix: its time and
/// mode). Elsewhere it is closed first, as it always was.
fn keep_for_the_tail(file: std::fs::File) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        Some(file)
    }
    #[cfg(not(unix))]
    {
        drop(file);
        None
    }
}

/// Test seam (cr-ecm17-2): runs in a failed write's cleanup after its
/// first removal failed and its handle was let go, before it tries again —
/// where another hand can change what stands at the name. Prefix-keyed
/// like the other hooks. Production never sets it.
#[cfg(test)]
pub(super) static BEFORE_SECOND_REMOVAL_HOOKS: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn before_the_second_removal(dst: &Path) {
    let hooks: Vec<AfterSourceOpenHook> = BEFORE_SECOND_REMOVAL_HOOKS
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(prefix, _)| dst.starts_with(prefix))
                .map(|(_, h)| Arc::clone(h))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook(dst);
    }
}

#[cfg(not(test))]
#[inline]
fn before_the_second_removal(_dst: &Path) {}

/// Test seam (TREE_FIDELITY slice 2): runs just before a failed write's
/// target is removed — after the look that found it the write's own. Keyed
/// by exact path. Production never sets it.
#[cfg(test)]
pub(super) static BEFORE_A_SETTLED_TARGET_IS_REMOVED: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

fn before_a_settled_target_is_removed(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<AfterSourceOpenHook> = BEFORE_A_SETTLED_TARGET_IS_REMOVED
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _dst)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

/// Test seam (resume-push-cut-leaves-no-partial): runs just before a failed
/// write's target is opened to be marked unfinished where its handle is
/// gone — after the look that found it the write's own. Keyed by exact
/// path. Production never sets it.
#[cfg(test)]
pub(super) static BEFORE_A_SETTLED_TARGET_IS_MARKED: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

fn before_a_settled_target_is_marked(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<AfterSourceOpenHook> = BEFORE_A_SETTLED_TARGET_IS_MARKED
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _dst)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

/// Test seam (cr-ecm15-1): runs once a run that keeps what exists has
/// made a destination's name and before it writes — where another hand
/// can put its own file under that name. Prefix-keyed like the copy
/// hooks. Production never sets it.
#[cfg(test)]
pub(super) static AFTER_CLAIM_HOOKS: std::sync::Mutex<
    Vec<(std::path::PathBuf, AfterSourceOpenHook)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_after_claim_hook(dst: &Path) {
    let hooks: Vec<AfterSourceOpenHook> = AFTER_CLAIM_HOOKS
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(prefix, _)| dst.starts_with(prefix))
                .map(|(_, h)| Arc::clone(h))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook(dst);
    }
}

#[cfg(not(test))]
#[inline]
fn run_after_claim_hook(_dst: &Path) {}

/// The reason a creation failed, as a file's failure: [`THE_NAME_IS_TAKEN`]
/// for a name taken under `new_only`, the system's own otherwise.
fn creation_failed(dst: &Path, error: std::io::Error, new_only: bool) -> eyre::Report {
    // TRANSFER_RULINGS T2 (a later retry): a retry kept off its place says
    // so in its own words.
    if let Some(refused) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::claims::PlaceRefused>())
    {
        return eyre::Report::new(refused.clone());
    }
    if new_only && error.kind() == std::io::ErrorKind::AlreadyExists {
        return eyre::eyre!(THE_NAME_IS_TAKEN);
    }
    eyre::Report::new(error).wrap_err(format!("creating {}", dst.display()))
}

pub const A_FILE_WHERE_A_COPY_WAS_LEFT: &str = "an incomplete copy was left at the destination \
     by this run, and a file stands there: --ignore-existing keeps it — remove it and retry, or \
     run without --ignore-existing";

/// What a write that fails after touching its in-place target does with
/// it (D-2026-09-29-2: "nothing that looks finished is left behind").
#[derive(Clone, Copy, Debug)]
enum OnFailure {
    /// Remove the target.
    Remove,
    /// Keep it for the next run to resume, one byte longer than the
    /// source so no compare can take it for a finished copy. `created`:
    /// the file did not exist before this write.
    KeepUnfinished { created: bool },
}

/// Make `file` one byte longer than its source: no compare — size, mtime
/// or content — can then match it, while a resume still finds every
/// block it already landed.
fn mark_unfinished(file: &std::fs::File, source_size: u64) -> std::io::Result<()> {
    file.set_len(source_size.saturating_add(1))
}

/// cr-ecm21-4: a resume's partial as its hold holds it — the handle every
/// block, the completion and a failure's cleanup go through, never the name
/// again — and which file it is.
struct HeldPartial {
    file: std::fs::File,
    identity: Option<(u64, u64)>,
    /// cr-ecm35-4: this run made it — a fresh partial — so it is this run's
    /// to account for when the record closes failed: left in place, one byte
    /// longer than its source, for the next run to resume.
    made: bool,
}

#[cfg(unix)]
impl HeldPartial {
    /// cr-ecm22-3: which file it is, or no hold — the file fails, and its
    /// completion with it. A look that failed was dropped, and with it the
    /// completion's check that the file is still the one at the name: one
    /// put there since was reported complete.
    fn of(file: std::fs::File, dst: &Path, made: bool) -> Result<Self> {
        let identity = Self::identity_of(&file, dst)?;
        Ok(Self {
            file,
            identity,
            made,
        })
    }

    /// Which file `file` is — the one held for `dst`.
    fn identity_of(file: &std::fs::File, dst: &Path) -> Result<Option<(u64, u64)>> {
        let looked = identity_fault(dst).and_then(|()| file.metadata());
        let meta = match looked {
            Ok(meta) => meta,
            Err(error) => {
                return Err(eyre::Report::new(error).wrap_err(format!(
                    "learning which file the resume partial {} is",
                    dst.display()
                )))
            }
        };
        Ok(file_identity(&meta))
    }
}

/// Test seam (cr-ecm24-5): a hold's making its partial private is refused,
/// by its path — a file this run may not set the mode of, which no test can
/// make without another user. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static PRIVATE_FAULTS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn private_fault(_dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if PRIVATE_FAULTS
        .lock()
        .is_ok_and(|faults| faults.iter().any(|at| at == _dst))
    {
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

/// Test seam (cr-ecm22-3): a hold's look at which file it holds fails, by
/// its path — an `fstat` that fails, which no test can make for real.
/// Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static IDENTITY_FAULTS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn identity_fault(_dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if IDENTITY_FAULTS
        .lock()
        .is_ok_and(|faults| faults.iter().any(|at| at == _dst))
    {
        return Err(std::io::Error::other("a look that failed"));
    }
    Ok(())
}

/// What the block hashes a destination sent for one resumed file were made
/// of (cr-ecm20-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeBaseline {
    /// The file there, as it was when it was hashed: blocks that match it
    /// are not sent.
    Hashed(crate::moved::Version),
    /// Nothing was hashed: every block is sent, into a fresh partial.
    Whole,
    /// cr-ecm30-1, cr-ecm31-2: nothing was hashed, and this is what was
    /// found when that was decided: `leaf`, the entry at the name itself —
    /// never through a link — and `end`, the file the name leads to (a
    /// link's chain followed), each as it stood, or nothing. The fresh
    /// partial replaces that and nothing else: anything else come to the
    /// name, or to its end, by the first block is left as it is, and the
    /// file fails. What was found and has simply gone leaves the name to the
    /// partial, made only while nothing has it.
    ///
    /// cr-ecm32-1: and `place`, where the name led — the directory the chain
    /// ends in and the name there — when that was found: the partial is
    /// made only where the hold's own resolution leads to the same place.
    /// A link of the chain redirected since, between two empty names, led
    /// the hold to make it at the other. (No place off Unix, where none is
    /// found; on Unix a place that cannot be found is `Unjustified`,
    /// cr-ecm33-3.)
    WholeOf {
        leaf: Option<crate::moved::Version>,
        end: Option<crate::moved::Version>,
        place: Option<crate::copy::Place>,
    },
    /// cr-ecm32-1: nothing was hashed, and nothing could justify a write: a
    /// look at the name, or at where it leads, failed. The file fails at its
    /// hold, and its retry compares afresh. Sent as unknown, the hold looked
    /// for itself and replaced whatever had come.
    Unjustified,
}

impl ResumeBaseline {
    /// Whether nothing was hashed: every block comes.
    pub fn is_whole(&self) -> bool {
        matches!(self, Self::Whole | Self::WholeOf { .. } | Self::Unjustified)
    }
}

/// cr-ecm20-2: hold a resume partial for its first block as the hashes
/// sent for it say. Hashed: the file is patched in place, so it is made
/// private and writable by its owner (600) through what holds it first —
/// or not written at all. Nothing hashed: a file there is not reused, for
/// a reader who has it open would read what the blocks write; it is
/// replaced by a fresh private partial (a link standing at the name is
/// written through, as ever, to a file made private). An error is the
/// file's: its blocks are passed over and it fails at its completion.
/// With no word of the hashes, as before.
///
/// cr-ecm20-1: and it says which file it holds — the file every block,
/// and the completion, must find at the name.
fn hold_partial(
    dst: &Path,
    total_size: u64,
    baseline: Option<ResumeBaseline>,
    within: Option<&crate::copy::Within>,
    claim: &crate::claims::Claimer,
) -> Result<Option<HeldPartial>> {
    hold_fault(dst)?;
    #[cfg(unix)]
    match baseline {
        Some(ResumeBaseline::Whole) => return hold_whole(dst, total_size, within, None, claim),
        Some(ResumeBaseline::WholeOf { leaf, end, place }) => {
            return hold_whole(dst, total_size, within, Some((leaf, end, place)), claim)
        }
        Some(ResumeBaseline::Unjustified) => eyre::bail!(
            "{} could not be looked at when it was compared; it is left as it is",
            dst.display()
        ),
        Some(ResumeBaseline::Hashed(version)) => {
            return hold_hashed(dst, total_size, &version, claim)
        }
        None => {}
    }
    let _ = baseline;
    let held = hold_partial_unfinished_made(dst, total_size, within, claim);
    // cr-ecm23-2: on Unix every block and the completion go through what
    // the hold holds, so a hold that cannot be had is the file's failure:
    // its first look that failed was dropped, and the completion, holding
    // nothing, opened the name and reported the file written.
    #[cfg(unix)]
    {
        let (file, made) =
            held.with_context(|| format!("holding the resume partial {}", dst.display()))?;
        HeldPartial::of(file, dst, made).map(Some)
    }
    // Elsewhere than Unix the partial is written by its name, as before.
    #[cfg(not(unix))]
    {
        if let Err(error) = held {
            log::warn!(
                "could not hold the resume partial {} unfinished: {error}",
                dst.display()
            );
        }
        Ok(None)
    }
}

#[cfg(unix)]
fn hold_whole(
    dst: &Path,
    total_size: u64,
    within: Option<&crate::copy::Within>,
    compared: Option<(
        Option<crate::moved::Version>,
        Option<crate::moved::Version>,
        Option<crate::copy::Place>,
    )>,
    claim: &crate::claims::Claimer,
) -> Result<Option<HeldPartial>> {
    // cr-ecm21-3, D-2026-11-23-1: something there — a file, or a link to
    // one — is replaced by a fresh private partial made in place: what
    // stands there is removed while it is still what was seen, and the
    // partial made at the empty name, private from the moment it exists.
    // Cut to nothing through the link, its bytes were gone before its mode
    // was set.
    // cr-ecm23-1: ready — private, at its length, and which file it is
    // known — before the hold has it, or it is removed. Learned after, a
    // look that failed left a partial nothing held.
    // cr-ecm25-2: and where NOTHING stands, the same, made only while
    // nothing has the name, in the directory held (cr-ecm24-1): a folder
    // replaced on its way cannot move where it is made.
    let conflict = || {
        eyre::eyre!(
            "something else came to stand at {} after it was compared; it is left as it is",
            dst.display()
        )
    };
    // TRANSFER_RULINGS T2: a name that leads to a file another name holds
    // is that clash, whatever else has changed there since it was compared —
    // a file whose other name was replaced by its own fresh partial reads as
    // changed, and would fail as that, and then be retried over the winner.
    if let Ok(found) = std::fs::metadata(dst) {
        if found.is_file() {
            claim
                .check(crate::claims::identity_of(&found))
                .map_err(eyre::Report::new)?;
        }
    }
    // cr-ecm31-2: the name itself first, never through a link, as the
    // comparison found it: a link put at a name found empty is not taken for
    // nothing. Followed, its empty end passed for the empty name, and the
    // partial was made where it pointed — another name.
    if let Some((leaf, ..)) = &compared {
        let now = match std::fs::symlink_metadata(dst) {
            Ok(meta) => Some(crate::moved::Version::of(&meta)),
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("looking at {}", dst.display()))
            }
        };
        let same = match (*leaf, now) {
            // The name empty: never anything there, or what was simply gone.
            (_, None) => true,
            (Some(was), Some(now)) => was == now,
            (None, Some(_)) => false,
        };
        if !same {
            return Err(conflict());
        }
    }
    let resolved = crate::copy::resolve_destination(dst, within)?;
    // cr-ecm32-1: and only where the comparison's resolution led.
    if let Some((_, _, Some(place))) = &compared {
        let now = resolved
            .place()
            .with_context(|| format!("looking at where {} leads", dst.display()))?;
        if &now != place {
            return Err(conflict());
        }
    }
    // TRANSFER_RULINGS T2: the fresh partial is claimed as it is made.
    let ready = |file: &std::fs::File| {
        let identity = HeldPartial::identity_of(file, dst)?;
        claim.claim(identity).map_err(eyre::Report::new)?;
        Ok(identity)
    };
    let unfinished = total_size.saturating_add(1);
    let seen = resolved
        .look()
        .with_context(|| format!("looking at {}", dst.display()))?;
    // cr-ecm30-1: and what the name leads to, as the comparison found it —
    // the file as it stood, or nothing — is what this hold may replace:
    // anything else there by now is left as it is, and the file fails.
    // Looked at only here, a file come there after the comparison was taken
    // for what prompted it, and replaced. cr-ecm31-2: gone, it leaves its
    // place to the partial, made only while nothing has it. Taken for a
    // conflict, a file simply gone failed the copy of its replacement.
    if let Some((_, end, _)) = compared {
        let same = match (end, seen) {
            // Its end empty: never anything there, or what was simply gone.
            (_, None) => true,
            (Some(version), Some(entry)) => entry.version == version,
            (None, Some(_)) => false,
        };
        if !same {
            return Err(conflict());
        }
    }
    // cr-ecm27-3: a link at the name — come there since the chain was
    // followed — is left as it is, and the file fails: replaced, the link
    // was overwritten.
    // cr-ecm29-2: and what it found is what the fresh partial may replace.
    // TRANSFER_RULINGS T2: what stands there is claimed before it is
    // replaced — held by another name, it is left as it is — and, where it
    // had no other name, its claim ends once it is gone.
    let (file, identity) = match seen {
        Some(seen) if crate::copy::is_link(seen.mode) => eyre::bail!(
            "{} became a link while it was being had; it is left as it is",
            dst.display()
        ),
        Some(seen) => {
            // TRANSFER_RULINGS T2 (a later retry): written only if it is the
            // entry's own.
            claim
                .claim_found(Some(seen.identity))
                .map_err(eyre::Report::new)?;
            let replaced = resolved.fresh(dst, unfinished, seen, ready)?;
            if seen.links <= 1 {
                claim.release(Some(seen.identity));
            }
            replaced
        }
        None => resolved.fresh_exclusive(dst, unfinished, ready)?,
    };
    while_a_file_is_made(dst);
    Ok(Some(HeldPartial {
        file,
        identity,
        made: true,
    }))
}

#[cfg(unix)]
fn hold_hashed(
    dst: &Path,
    total_size: u64,
    hashed: &crate::moved::Version,
    claim: &crate::claims::Claimer,
) -> Result<Option<HeldPartial>> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    // Had as it was hashed — to be read — made private and writable
    // through that, and only then opened to be written: the same file.
    // cr-ecm28-1: neither open waits — a FIFO put in its place cannot hold
    // the hold — and what was opened is a regular file.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dst)
        .with_context(|| format!("opening the resume partial {}", dst.display()))?;
    while_a_file_is_made(dst);
    // cr-ecm20-1: and the file hashed, unchanged since: blocks that match
    // what was hashed are not sent, and another file, or this one written
    // since, would be patched into the wrong bytes and reported complete.
    let seen = held.metadata()?;
    if !seen.is_file() {
        eyre::bail!("{} is no longer a regular file", dst.display());
    }
    // TRANSFER_RULINGS T2: claimed before it is made private and patched —
    // and a file another name holds is that clash, changed since or not.
    // And (a later retry) only if it is the entry's own.
    claim.claim_found_looked(&seen).map_err(eyre::Report::new)?;
    if crate::moved::Version::of(&seen) != *hashed {
        eyre::bail!(
            "{} is not the file whose blocks were hashed: it changed, or was replaced, since",
            dst.display()
        );
    }
    held.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| {
            format!(
                "making the resume partial {} private before it is patched",
                dst.display()
            )
        })?;
    // cr-ecm27-4: made private to be had, and until it is had any failure
    // puts its mode back through the handle that changed it. A writable
    // reopen that failed left it 0600.
    let undo = |error: eyre::Report| {
        let _ = held.set_permissions(std::fs::Permissions::from_mode(seen.mode() & 0o7777));
        error
    };
    let file = hashed_reopen_fault(dst)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(dst)
        })
        .with_context(|| format!("opening the resume partial {}", dst.display()))
        .map_err(undo)?;
    let same = held.metadata().and_then(|was| {
        file.metadata()
            .map(|now| (was.dev(), was.ino()) == (now.dev(), now.ino()))
    });
    if !matches!(same, Ok(true)) {
        return Err(undo(eyre::eyre!(
            "the resume partial {} changed while it was made private",
            dst.display()
        )));
    }
    // cr-ecm28-4: which file it is is learned before its length changes, and
    // a length the system refuses (`EFBIG`) puts its mode back too: marked
    // after the rollback was let go, a refusal left a 0644 file 0600.
    let now = file
        .metadata()
        .with_context(|| format!("looking at the resume partial {}", dst.display()))
        .map_err(undo)?;
    let identity = HeldPartial::identity_of(&file, dst).map_err(undo)?;
    if now.is_file() && now.len() <= total_size {
        mark_fault(dst)
            .and_then(|()| mark_unfinished(&file, total_size))
            .with_context(|| format!("marking {} unfinished", dst.display()))
            .map_err(undo)?;
    }
    Ok(Some(HeldPartial {
        file,
        identity,
        made: false,
    }))
}

/// Test seam (cr-ecm28-4): marking a hashed hold's partial unfinished
/// refused, by path — a file-size limit (`EFBIG`), which no test sets for a
/// whole process. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static MARK_FAULTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn mark_fault(_dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if MARK_FAULTS
        .lock()
        .is_ok_and(|faults| faults.iter().any(|at| at == _dst))
    {
        return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
    }
    Ok(())
}

/// Test seam (cr-ecm27-4): the hashed hold's writable reopen refused, by
/// path. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static HASHED_REOPEN_FAULTS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn hashed_reopen_fault(_dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if HASHED_REOPEN_FAULTS
        .lock()
        .is_ok_and(|faults| faults.iter().any(|at| at == _dst))
    {
        return Err(std::io::Error::from_raw_os_error(libc::EMFILE));
    }
    Ok(())
}

/// Test seam (cr-ecm21-5): a hold that fails with this kind of error, by
/// its path — a read-only volume, say, which no test can make for real.
/// Production never sets it.
#[cfg(test)]
pub(crate) static HOLD_FAULTS: std::sync::Mutex<Vec<(PathBuf, std::io::ErrorKind)>> =
    std::sync::Mutex::new(Vec::new());

fn hold_fault(_dst: &Path) -> Result<()> {
    #[cfg(test)]
    {
        let fault = HOLD_FAULTS.lock().ok().and_then(|faults| {
            faults
                .iter()
                .find(|(at, _)| at == _dst)
                .map(|(_, kind)| *kind)
        });
        if let Some(kind) = fault {
            return Err(eyre::Report::new(std::io::Error::from(kind))
                .wrap_err(format!("holding the resume partial {}", _dst.display())));
        }
    }
    Ok(())
}

/// cr-win-1: hold a resume partial one byte longer than its source before
/// the first block patches it (see [`TransferSink::hold_resume_partial`]).
/// Created when missing, as the block writes would create it. Elsewhere
/// than Unix its failure is passed over — a partial this end cannot open
/// for writing cannot be patched either, so its blocks fail and the file is
/// reported; on Unix it is the file's failure (cr-ecm23-2).
#[cfg(all(test, unix))]
fn hold_partial_unfinished(
    dst: &Path,
    total_size: u64,
    within: Option<&crate::copy::Within>,
) -> std::io::Result<std::fs::File> {
    hold_partial_unfinished_made(dst, total_size, within, &crate::claims::Claimer::none())
        .map(|(file, _)| file)
}

/// [`hold_partial_unfinished`], saying whether it made the partial
/// (cr-ecm35-4): on Unix by a creation that fails if the name is taken, and
/// only then by opening what has it. Elsewhere it cannot tell, and says not.
fn hold_partial_unfinished_made(
    dst: &Path,
    total_size: u64,
    within: Option<&crate::copy::Within>,
    claim: &crate::claims::Claimer,
) -> std::io::Result<(std::fs::File, bool)> {
    // cr-ecm19-4: a partial made here is made private (600), and one here
    // already is made so through this handle — whatever the mask it was
    // made under — before a block patches it. cr-ecm24-1: on Unix it is had
    // where the chain of links at the name ends, checked against the
    // destination and in the directory held, as every partial is.
    #[cfg(unix)]
    let opened = crate::copy::resolve_destination(dst, within)
        .map_err(|error| std::io::Error::other(format!("{error:#}")))
        .and_then(
            |resolved| match resolved.open(libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL) {
                Ok(file) => Ok((file, true)),
                Err(taken) if taken.kind() == std::io::ErrorKind::AlreadyExists => {
                    resolved.open(libc::O_WRONLY).map(|file| (file, false))
                }
                Err(error) => Err(error),
            },
        );
    #[cfg(not(unix))]
    let opened = {
        let _ = within;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dst)
            .map(|file| (file, false))
    };
    opened.and_then(|(file, made)| {
        while_a_file_is_made(dst);
        #[cfg(unix)]
        identity_fault(dst)?;
        let meta = file.metadata()?;
        // TRANSFER_RULINGS T2: claimed before anything of it is changed —
        // and (a later retry) one found there, not made, only if it is the
        // entry's own.
        if meta.is_file() {
            if made {
                claim.claim_looked(&meta)?;
            } else {
                claim.claim_found_looked(&meta)?;
            }
        }
        // cr-ecm24-5: a partial that cannot be made private is not written:
        // the hold fails, and the file with it. The refusal was logged, and
        // the file patched with whatever mode it had.
        #[cfg(unix)]
        if meta.is_file() {
            use std::os::unix::fs::PermissionsExt as _;
            private_fault(dst)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        if meta.is_file() && meta.len() <= total_size {
            mark_unfinished(&file, total_size)?;
        }
        Ok((file, made))
    })
}

/// cr-win-1: settle a target whose write failed after touching it, so it
/// can never pass for a finished copy — the same-size, write-time-stamped
/// file a failed metadata tail used to leave was skipped by every compare,
/// on a retry pass and on any later run. `handle` is this write's own open
/// handle when it still has one: a holder that blocks the removal cannot
/// block marking through it, and the removal is tried again once it is
/// closed (a filesystem that refuses to unlink an open file). Returns what
/// the failure reason should add when an incomplete copy stays behind.
/// What settling a failed target left behind: the note the failure
/// reason carries when an incomplete copy stayed, and whether the target
/// was positively removed (cr-rework-3: the retry loop stops treating a
/// path as this run's leftover once its copy is gone).
#[derive(Debug, Default)]
struct Settled {
    note: Option<String>,
    removed: bool,
    /// D-2026-11-24-1: this write's incomplete copy stayed at the
    /// destination. `note` says so to people; this says so to the code.
    left: bool,
}

const REMOVED: Settled = Settled {
    note: None,
    removed: true,
    left: false,
};

fn settle_failed_target(
    dst: &Path,
    within: Option<&crate::copy::Within>,
    handle: Option<std::fs::File>,
    source_size: u64,
    on_failure: OnFailure,
    claim: &crate::claims::Claimer,
) -> Settled {
    settle_failed_target_known(dst, within, handle, source_size, on_failure, None, claim)
}

/// ci-claim-outlives-file (TRANSFER_RULINGS T2: a claim lasts as long as the
/// file it names): how many names the file `file` is open on has, where the
/// system says. Asked before a removal — one name, and the removal takes the
/// last — never after it: a filesystem that keeps an open file's name until
/// it is closed (NFS), or cannot look at a file with no name, does not say
/// "none" then.
fn names_of(file: &std::fs::File) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        file.metadata().ok().map(|found| found.nlink())
    }
    // Nothing is claimed where no look gives a file's identity.
    #[cfg(not(unix))]
    {
        let _ = file;
        None
    }
}

/// [`settle_failed_target`] for a write that knows which file it made,
/// `known`, though it may hold no handle to it any more (cr-ecm18-1).
///
/// TREE_FIDELITY slice 2: with a root, `within`, what stands at `dst` is
/// looked at and removed by its name in the directory that holds it — that
/// directory reached beneath the root once, before the first look, and
/// held to the last removal; never through a link. By its path, a
/// directory on the way exchanged between the look and the removal led
/// both wherever it pointed.
///
/// ci-claim-outlives-file: where the removal leaves the file this write held
/// with no name, its claim under `claim`'s name ends with it. Kept, the run
/// held a number the system had given back: ext4 and XFS give it to the next
/// file made, and that file — another entry's, in the same run — failed as
/// "the same file as" this one, never retried, an empty file left at its
/// name.
fn settle_failed_target_known(
    dst: &Path,
    within: Option<&crate::copy::Within>,
    handle: Option<std::fs::File>,
    source_size: u64,
    on_failure: OnFailure,
    known: Option<(u64, u64)>,
    claim: &crate::claims::Claimer,
) -> Settled {
    let place = HeldName::of(dst, within);
    let mark = |handle: Option<&std::fs::File>| match handle {
        Some(file) => mark_unfinished(file, source_size),
        None => {
            before_a_settled_target_is_marked(dst);
            place
                .open_to_mark(dst, within)
                .and_then(|file| mark_unfinished(&file, source_size))
        }
    };
    let remove = || {
        before_a_settled_target_is_removed(dst);
        place.remove(dst)
    };
    let identity_at = |dst: &Path| place.identity(dst);
    match on_failure {
        OnFailure::Remove => {
            // cr-ecm15-1: a write that still holds its file removes the
            // destination only while THAT file stands at the name. One
            // put there since — moved over the name while a record was
            // arriving — is somebody's: the write's own copy is gone from
            // the name already, and nothing there is removed. (Where the
            // system does not say which file is which, as before.)
            //
            // cr-ecm17-2: and three cases, not two. The name may be the
            // file held (removed, as ever); a LINK to it — a write through a
            // link holds what the link names, and removing the name takes
            // the link and leaves the partial, which was then reported
            // removed: it is marked through the handle and reported left in
            // place; or somebody else's file, left alone. Asked again
            // before the second removal, for the name can change between.
            let held = handle
                .as_ref()
                .and_then(|file| file.metadata().ok())
                .as_ref()
                .and_then(file_identity)
                .or(known);
            let followed_to_held = || held.is_some_and(|held| place.followed(dst) == Some(held));
            let not_its_own = || held.is_some_and(|held| identity_at(dst) != Some(held));
            // ci-claim-outlives-file: what a removal takes — which file, and
            // how many names it has as it goes: the file held, through its
            // handle; else the file at the name, looked at.
            let going = |handle: Option<&std::fs::File>| match handle {
                Some(file) => held.zip(names_of(file)),
                None => place.names(dst),
            };
            // Its last name removed, the file is claimed by nobody any more.
            let ended = |gone: Option<((u64, u64), u64)>| {
                if let Some((which, had)) = gone {
                    if had <= 1 {
                        claim.release(Some(which));
                    }
                }
            };
            let left_through_a_link = |marked: std::io::Result<()>| {
                let note = match marked {
                    Ok(()) => format!(
                        "{INCOMPLETE_LEFT_IN_PLACE}: its name is a link to it, which is not \
                         this run's to remove, so it was left one byte longer than the source"
                    ),
                    Err(mark_error) => format!(
                        "{INCOMPLETE_LEFT_IN_PLACE}: its name is a link to it, and it could not \
                         be marked unfinished ({mark_error})"
                    ),
                };
                Settled {
                    note: Some(note),
                    removed: false,
                    left: true,
                }
            };
            if not_its_own() {
                if !followed_to_held() {
                    // Gone from the name already: claimed while it has none.
                    if handle.as_ref().and_then(names_of) == Some(0) {
                        claim.release(held);
                    }
                    return REMOVED;
                }
                return left_through_a_link(mark(handle.as_ref()));
            }
            let gone = going(handle.as_ref());
            if remove().is_ok() {
                ended(gone);
                return REMOVED;
            }
            let marked = mark(handle.as_ref());
            drop(handle);
            before_the_second_removal(dst);
            // cr-ecm18-3: the same three cases as before the first: a link
            // put there since, to the file held, leaves the partial
            // reachable at the name — it was reported removed.
            if not_its_own() {
                if !followed_to_held() {
                    return REMOVED;
                }
                return left_through_a_link(marked);
            }
            let gone = going(None);
            let remove_error = match remove() {
                Ok(()) => {
                    ended(gone);
                    return REMOVED;
                }
                Err(error) => error,
            };
            let note = Some(match marked {
                Ok(()) => format!(
                    "{INCOMPLETE_LEFT_IN_PLACE}: it could not be removed ({remove_error}), \
                     so it was left one byte longer than the source"
                ),
                Err(mark_error) => format!(
                    "{INCOMPLETE_LEFT_IN_PLACE}: it could not be removed ({remove_error}) \
                     or marked unfinished ({mark_error})"
                ),
            });
            Settled {
                note,
                removed: false,
                left: true,
            }
        }
        OnFailure::KeepUnfinished { created } => {
            let marked = mark(handle.as_ref());
            // cr-ecm20-3: a partial kept for the next run is private and
            // writable by its owner again (600), through the handle it was
            // written through: a failure after the copy gave it its
            // source's mode — read-only, say — left it so, and the retry
            // could not write to it.
            #[cfg(unix)]
            if let Some(file) = handle.as_ref() {
                use std::os::unix::fs::PermissionsExt as _;
                if let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                    log::warn!(
                        "could not make the resume partial {} writable again: {error}",
                        dst.display()
                    );
                }
            }
            if let Err(error) = &marked {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::warn!(
                        "could not mark the resume partial {} unfinished: {error}",
                        dst.display()
                    );
                }
            }
            // A partial this run made stays, unless it is gone.
            let left = created
                && !matches!(&marked, Err(error) if error.kind() == std::io::ErrorKind::NotFound);
            let note = left.then(|| match &marked {
                Ok(()) => format!(
                    "{INCOMPLETE_LEFT_IN_PLACE}, one byte longer than the source, for the \
                     next run to resume"
                ),
                Err(error) => format!("{INCOMPLETE_LEFT_IN_PLACE}: {error}"),
            });
            Settled {
                note,
                removed: false,
                left,
            }
        }
    }
}

/// A file write that failed, with whether settling removed its target
/// (cr-rework-3) — carried beside the error, never in its text, so the
/// reason stays the failure's own (`source:` and the rest).
pub(super) struct FailedWrite {
    error: eyre::Report,
    removed: bool,
}

impl From<eyre::Report> for FailedWrite {
    fn from(error: eyre::Report) -> Self {
        Self {
            error,
            removed: false,
        }
    }
}

impl FailedWrite {
    fn settled(error: eyre::Report, settled: Settled) -> Self {
        Self {
            error: with_settle_note(error, settled.note, settled.left),
            removed: settled.removed,
        }
    }
}

/// [`per_file_failure`] for a [`FailedWrite`]: the outcome also names the
/// path among those whose incomplete copy this write removed.
fn failed_write_outcome(
    dst_root: &Path,
    name: impl Into<EntryName>,
    failed: FailedWrite,
) -> Result<SinkOutcome> {
    let name = name.into();
    let relative_path = &name;
    let mut outcome = per_file_failure(dst_root, &name, failed.error)?;
    if failed.removed {
        outcome.mark_removed_incomplete(relative_path);
    }
    Ok(outcome)
}

/// Attach [`settle_failed_target`]'s note, if any, to a file's failure —
/// as [`LeftInPlace`] when the copy stayed (D-2026-11-24-1).
fn with_settle_note(error: eyre::Report, note: Option<String>, left: bool) -> eyre::Report {
    match note {
        Some(note) if left => error.wrap_err(LeftInPlace(note)),
        Some(note) => error.wrap_err(note),
        None => error,
    }
}

/// cr-ssc4-2: the destination file a local copy is writing, settled on
/// every exit but the validated success. The in-place model
/// (D-2026-09-29-2) already overwrote whatever was there; what must never
/// remain is a truncated or partial file that a later compare could take
/// for a finished copy. Armed when the copy starts, disarmed only after
/// the post-copy validation and the metadata tail succeed. A plain copy
/// removes its target; a resume copy keeps its partial — the resumable
/// state by design (D-2026-07-09-1 Q2) — one byte longer than the source
/// (cr-win-1). `settle` reports what stayed behind; `Drop` covers a panic.
struct PartialTarget<'a> {
    dst: &'a Path,
    /// The root it is written beneath, to be settled beneath.
    within: Option<&'a crate::copy::Within>,
    source_size: u64,
    armed: Option<OnFailure>,
    /// cr-ecm15-1: the file this write MADE at `dst`, where the system
    /// says which file is which. Only that file is this write's to
    /// remove: one put under the name since is somebody's.
    made: Option<(u64, u64)>,
    /// cr-ecm19-1: the file a resume HAS, for its failure to be marked
    /// through — not whatever stands at the name by then.
    held: Option<std::fs::File>,
    /// cr-ecm33-1: the write's open followed a link standing at the name,
    /// as an ordinary copy's does: the name may be a link that leads to
    /// `made`. An exclusive creation's never does.
    follows: bool,
    /// ci-claim-outlives-file: what the write claims with — a claim that
    /// ends where settling leaves the file held with no name.
    claim: crate::claims::Claimer,
}

impl<'a> PartialTarget<'a> {
    fn new(
        dst: &'a Path,
        source_size: u64,
        within: Option<&'a crate::copy::Within>,
        claim: crate::claims::Claimer,
    ) -> Self {
        Self {
            dst,
            within,
            source_size,
            armed: None,
            made: None,
            held: None,
            follows: false,
            claim,
        }
    }

    /// ci-claim-outlives-file: its file is gone from the name; with no name
    /// left at all, the claim on it ends.
    fn gone(&self) {
        if self.held.as_ref().and_then(names_of) == Some(0) {
            self.claim.release(self.made);
        }
    }

    // Off Linux only now: there the local copy arms for what it opened.
    #[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
    fn arm(&mut self, on_failure: OnFailure) {
        self.armed = Some(on_failure);
    }

    /// Armed for a file this write HAS (cr-ecm19-1): a failure settles it
    /// through a handle to it.
    ///
    /// cr-ecm20-4: a handle that cannot be held for it is an error, before
    /// anything is written — it was let go quietly, and the failure was
    /// settled by name after all.
    /// cr-ecm24-2: with the handle had for it while the partial was had —
    /// a duplicate taken here, after a fresh partial had replaced the
    /// destination, could be refused with nothing held to undo it.
    fn arm_held(&mut self, held: std::fs::File, on_failure: OnFailure) {
        self.held = Some(held);
        self.armed = Some(on_failure);
    }

    /// Armed to remove on failure the file this write made and holds
    /// (cr-ecm15-1) — that file, and no other that comes to stand there.
    fn arm_made(&mut self, made: &std::fs::File) {
        self.made = made.metadata().ok().as_ref().and_then(file_identity);
        self.armed = Some(OnFailure::Remove);
    }

    /// cr-ecm33-1: armed to remove on failure the file an ordinary copy
    /// opened — through a link at the name, it may be — and that file and
    /// no other.
    ///
    /// cr-ecm33-2: and the cleanup HOLDS it — the handle the copy writes
    /// through, still writable — so that what it cannot remove (a barred
    /// directory) it marks unfinished through that handle. Opened again by
    /// name to be marked, a file given its read-only source's mode by the
    /// copy could not be, and was left at its source's size, which a retry
    /// comparing sizes skips.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn arm_opened(&mut self, opened: std::fs::File) {
        self.arm_made(&opened);
        self.follows = true;
        self.held = Some(opened);
    }

    /// cr-ecm34-2: armed for the file an exclusive copy made, as
    /// [`arm_made`](Self::arm_made) — the name must be that very file — and
    /// holding it, the handle the copy writes through, so that what it
    /// cannot remove it marks unfinished through that handle.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn arm_made_held(&mut self, made: std::fs::File) {
        self.arm_made(&made);
        self.held = Some(made);
    }

    /// What the cleanup holds, for the write to go through.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn held_file(&self) -> Option<&std::fs::File> {
        self.held.as_ref()
    }

    /// The file this write made no longer stands at its name: what does
    /// is not this write's to touch. cr-ecm33-1: for a write whose open
    /// followed a link, the name may be a link that leads to it.
    ///
    /// TREE_FIDELITY slice 2: looked at by its name in the directory that
    /// holds it, beneath the root, as the settling that follows is.
    fn no_longer_its_own(&self) -> bool {
        self.made.is_some_and(|made| {
            let place = HeldName::of(self.dst, self.within);
            place.identity(self.dst) != Some(made)
                && !(self.follows && place.followed(self.dst) == Some(made))
        })
    }

    fn disarm(&mut self) {
        self.armed = None;
    }

    fn settle(&mut self, error: eyre::Report) -> FailedWrite {
        if self.armed.is_some() && self.no_longer_its_own() {
            // Its copy is gone from the name: nothing of this run's is
            // left there, and nothing there is removed.
            self.armed = None;
            self.gone();
            return FailedWrite::settled(error, REMOVED);
        }
        match self.armed.take() {
            Some(on_failure) => FailedWrite::settled(
                error,
                settle_failed_target(
                    self.dst,
                    self.within,
                    self.held.take(),
                    self.source_size,
                    on_failure,
                    &self.claim,
                ),
            ),
            None => FailedWrite::from(error),
        }
    }
}

impl Drop for PartialTarget<'_> {
    fn drop(&mut self) {
        if let Some(on_failure) = self.armed.take() {
            if self.no_longer_its_own() {
                self.gone();
                return;
            }
            let _ = settle_failed_target(
                self.dst,
                self.within,
                self.held.take(),
                self.source_size,
                on_failure,
                &self.claim,
            );
        }
    }
}

/// Test seam (cr-win-1): runs at the start of every metadata tail — an
/// `Err` stands in for a tail the destination refuses (a named stream,
/// attributes, a flush), which only a Windows volume can be made to do
/// deterministically. Prefix-keyed like the copy hooks. Production never
/// sets it.
#[cfg(test)]
pub(crate) static METADATA_TAIL_FAULT_PREFIXES: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_metadata_tail_fault_hook(dst: &Path) -> Result<()> {
    let faulted = METADATA_TAIL_FAULT_PREFIXES
        .lock()
        .map(|g| g.iter().any(|prefix| dst.starts_with(prefix)))
        .unwrap_or(false);
    if faulted {
        eyre::bail!("injected metadata-tail fault on {}", dst.display());
    }
    Ok(())
}

#[cfg(not(test))]
#[inline]
fn run_metadata_tail_fault_hook(_dst: &Path) -> Result<()> {
    Ok(())
}

/// Shared tail of the File-payload write: dry-run gate, parent mkdir,
/// resume/compare/copy cascade, mtime preservation.
///
/// ssc-4 (SOURCE_SIDE_CONTAINMENT D-C, A12): the source is opened ONCE
/// and every source fact — the pre-copy length check against the
/// manifest, the compare, the bytes, the post-copy re-stat, the mtime —
/// comes from that handle; the cascade (`copy_opened`, `resume_copy_from`)
/// never re-opens the path, so an atomic replacement of the source path
/// between open and copy lands the opened inode's bytes or nothing.
/// Source-side failures carry the `source:` prefix like every other
/// carrier's; a size that drifted is reported and the partial removed.
fn copy_resolved_file_payload(
    src: &Path,
    read: &SourceRead<'_>,
    dst: &Path,
    header: &FileHeader,
    config: &FsSinkConfig,
    within: Option<&crate::copy::Within>,
) -> std::result::Result<SinkOutcome, FailedWrite> {
    use eyre::eyre;
    // R58-F4: dry-run must be side-effect-free. Bail before the
    // parent-mkdir so a dry-run doesn't create destination
    // directories on disk.
    if config.dry_run {
        return Ok(SinkOutcome::written(1, 0));
    }

    // cr-ecm32-3: without waiting, and only a regular file.
    let mut src_file = read
        .open(src)
        .map_err(|e| eyre!("source: cannot open: {e}"))?;
    let src_meta = src_file
        .metadata()
        .map_err(|e| eyre!("source: cannot stat: {e}"))?;
    if src_meta.len() != header.size {
        return Err(eyre!(
            "{}",
            crate::remote::transfer::payload::changed_size_reason(header.size, src_meta.len())
        )
        .into());
    }
    run_after_source_open_hook(src);

    if let Some(parent) = dst.parent() {
        // Mend 4: said as what happened, by its type.
        crate::copy::create_dirs_within(parent, within).map_err(|error| {
            eyre::Report::new(
                crate::remote::transfer::faulted_path::DestinationNotMade::new(parent, error),
            )
        })?;
    }

    crate::windows_metadata::validate_payload(header.windows_metadata.as_ref())
        .with_context(|| format!("validating Windows metadata for {}", header.relative_path))?;
    // TRANSFER_RULINGS T2 (a later retry): a retry whose diff found the
    // place empty makes it, as a run that keeps what exists does.
    prepare_to_write(
        dst,
        header.windows_metadata.as_ref(),
        config.ignore_existing || config.claimer(header).must_make(),
    )?;

    let mut partial = PartialTarget::new(dst, header.size, within, config.claimer(header));
    let landed = copy_and_stamp_opened(
        &mut src_file,
        &src_meta,
        src,
        dst,
        header,
        config,
        &mut partial,
        within,
    );
    landed.map_err(|error| partial.settle(error))
}

/// 2026-10-07 defect (a): whether this copy can open `dst` for writing,
/// before anything arms the cleanup for it. Opening without `truncate`
/// changes nothing; every copy path opens the destination the same way
/// (none removes it first — `fclonefileat` refuses an existing target and
/// falls through), so this fails exactly when the copy itself would. A
/// missing destination is fine: anything created from here on is this
/// copy's.
///
/// (Off Linux only: there the copy opens its destination once, cr-ecm32-2.)
///
/// cr-ecm31-4: opened without waiting — a FIFO there that no one reads is
/// refused at once — and only a regular file is this copy's to write: a
/// FIFO with a reader, or a device, fails the file, left as it is. Opened
/// to be written as any file is, a FIFO waited for a reader, and the
/// transfer with it.
#[cfg(not(all(unix, not(target_os = "macos"))))]
fn probe_destination_writable(dst: &Path, claim: &crate::claims::Claimer) -> Result<()> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(libc::O_NONBLOCK);
    }
    match open.open(dst) {
        Ok(file) if file.metadata().is_ok_and(|found| found.is_file()) => {
            // TRANSFER_RULINGS T2: the file there, claimed from this look —
            // and (a later retry) only if it is the entry's own.
            match file
                .metadata()
                .and_then(|found| claim.claim_found_looked(&found))
            {
                Ok(()) => Ok(()),
                Err(clash) => Err(eyre::Report::new(clash)),
            }
        }
        Ok(_) => Err(eyre::eyre!("{} is not a regular file", dst.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ENXIO) => Err(eyre::eyre!(
            "{} is a FIFO no one reads, not a regular file",
            dst.display()
        )),
        // The same bare error the copy's own open would have raised, so the
        // reason a user sees is unchanged.
        Err(error) => Err(eyre::Report::new(error)),
    }
}

/// The copy cascade and metadata tail of [`copy_resolved_file_payload`],
/// arming `partial` the moment the target is touched so the caller can
/// settle any failure from here on (cr-ssc4-2, cr-win-1).
#[allow(clippy::too_many_arguments)]
fn copy_and_stamp_opened(
    src_file: &mut std::fs::File,
    src_meta: &std::fs::Metadata,
    src: &Path,
    dst: &Path,
    header: &FileHeader,
    config: &FsSinkConfig,
    partial: &mut PartialTarget<'_>,
    within: Option<&crate::copy::Within>,
) -> Result<SinkOutcome> {
    use eyre::eyre;
    let mut did_copy = false;
    let mut resumed: Option<std::fs::File> = None;
    // TRANSFER_RULINGS T2: what this write claims with.
    let claim = config.claimer(header);
    // cr-ecm14-2: a run that keeps what exists makes the name first, by
    // a creation that fails if anything has it — and what it made is its
    // own from here: removed, should the copy fail (cr-ecm13-1: with
    // `--resume` too — nothing is kept that a later pass would have to
    // tell from somebody's file).
    //
    // cr-ecm15-1: and it KEEPS HOLD of what it made. The bytes, the time
    // and the mode go through that handle, and the name is not opened
    // again: it was made, let go, and opened by name to be written, which
    // truncated whatever another hand had put there in between.
    // TRANSFER_RULINGS T2 (a later retry): so does a retry of an entry whose
    // place its diff found empty — made only if nothing has come to it.
    let made_here = config.ignore_existing || claim.must_make();
    let made = if made_here {
        let made = create_to_write(dst, true, false, within, &claim)
            .map_err(|error| creation_failed(dst, error, true))?;
        // cr-ecm34-2 (Linux): and the cleanup HOLDS it — the handle the
        // copy writes through, still writable — as an ordinary copy's does
        // (cr-ecm33-2), its check that the name is that very file kept: what
        // it cannot remove it marks unfinished through that handle. Held
        // here only, a file given its read-only source's mode could not be
        // opened again to be marked, and was left at its source's size.
        #[cfg(all(unix, not(target_os = "macos")))]
        let made = {
            partial.arm_made_held(made);
            None
        };
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let made = {
            partial.arm_made(&made);
            Some(made)
        };
        run_after_claim_hook(dst);
        made
    } else {
        None
    };
    if made_here {
        // A file just made holds nothing to resume: one copy, whole.
        #[cfg(all(unix, not(target_os = "macos")))]
        let written = partial.held_file();
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let written = made.as_ref();
        let written = written.ok_or_else(|| eyre!("the made destination is not held"))?;
        let sizer = BufferSizer::default();
        crate::copy::copy_opened_into(src_file, written, header.size, &sizer)?;
        run_after_copy_fault_hook(dst).map_err(|e| eyre!("source: read error: {e}"))?;
        did_copy = true;
    } else if config.resume {
        // cr-win-1: the partial is kept for the next run to resume, and
        // `resume_copy_from` holds it one byte longer than the source until
        // it completes; a failure after that keeps it marked the same way.
        let created = std::fs::symlink_metadata(dst).is_err();
        // cr-ecm19-1: the partial is HAD first, and nothing is armed until
        // it is: one that cannot be had is left exactly as it stands. Armed
        // before, a failure to have it was settled by name — a file this run
        // could write but not take was cut to one byte longer than the
        // source. From here a failure marks the partial through a handle to
        // it, not whatever stands at the name.
        let (mut held, cleanup, held_len) = crate::copy::open_resume_partial_claimed(
            dst,
            Some(crate::wire_metadata::permissions_mode(src_meta)),
            header.size,
            within,
            &claim,
        )
        .with_context(|| format!("resume copy {}", header.relative_path))?;
        partial.arm_held(cleanup, OnFailure::KeepUnfinished { created });
        // cr-ecm20-4: and the handle it is written through is kept for the
        // tail: its time is given through it, and it is delivered only
        // while it is what the name holds. cr-ecm25-1: that same handle,
        // carried through the copy — none is taken once the partial is had:
        // one duplicated here, after a fresh partial had replaced the
        // destination, could be refused with the destination's bytes gone.
        run_after_claim_hook(dst);
        // TRANSFER_RULINGS T3: where the copy can be a clone, it is one —
        // into what was had above, which a resume may write in place (a
        // file with a second name was replaced by a fresh partial there);
        // where the system refuses it, the partial is as it was, compared.
        let cloned =
            crate::copy::resume_clone_through(src_file, header.size, &mut held, held_len, dst)
                .with_context(|| format!("resume copy {}", header.relative_path))?;
        let outcome = match cloned {
            Some(outcome) => outcome,
            None => {
                crate::copy::resume_copy_through(src_file, header.size, &mut held, held_len, dst, 0)
                    .with_context(|| format!("resume copy {}", header.relative_path))?
            }
        };
        resumed = Some(held);
        did_copy = outcome.cloned || outcome.bytes_transferred > 0;
        run_after_claim_hook(dst);
    } else if crate::copy::file_needs_copy_with_mode_opened(
        src_file,
        src_meta,
        dst,
        config.compare_mode,
    )? {
        let sizer = BufferSizer::default();
        // cr-ecm32-2: on Linux the destination is opened once — a regular
        // file, checked before it is cut — the cleanup is armed for that
        // file and no other, and the copy goes through what was opened, the
        // same cascade on descriptors. Probed, armed, then opened again by
        // name, a FIFO put there between was refused by the copy and removed
        // by a cleanup armed for whatever stood at the name. 2026-10-07
        // defect (a) holds as before: one this copy cannot open is not
        // armed for at all.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // The source's path is for the clone paths elsewhere.
            let _ = src;
            // TRANSFER_RULINGS T2: claimed as it is opened, before it is cut.
            let target = crate::copy::create_regular_claimed(dst, within, false, &claim)
                .map_err(eyre::Report::new)?;
            // cr-ssc4-2: from here until the validated success, any exit
            // removes what was opened — and only while it stands at the
            // name, or a link there leads to it — so nothing partial can
            // pass for a finished copy.
            partial.arm_opened(target);
            let target = partial
                .held_file()
                .ok_or_else(|| eyre!("the opened destination is not held"))?;
            crate::copy::copy_opened_into(src_file, target, header.size, &sizer)?;
        }
        // Elsewhere the copy goes by the name, as before: macOS clones into
        // an absent name, and Windows clones with handles of its own.
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            // 2026-10-07 defect (a): arm the cleanup only for a destination
            // this copy can write. One it cannot open — a folder in the way,
            // a file the user may not write — is not this copy's: the
            // cleanup would delete the user's file without having written a
            // byte, or report a folder as this run's incomplete copy.
            // TRANSFER_RULINGS T2: a file there is claimed as the probe
            // opens it, before anything of it is changed.
            probe_destination_writable(dst, &claim)?;
            // cr-ssc4-2: from here until the validated success, any exit
            // removes the destination, so nothing partial can pass for a
            // finished copy.
            partial.arm(OnFailure::Remove);
            crate::copy::copy_opened(src_file, src, dst, header.size, &sizer, false)?;
            // And a file the copy made where nothing stood (macOS clones
            // into an empty name) is claimed once it is made. Held by another
            // name by then, it is that name's writer's: left to it, unremoved.
            // (Known gap: off Linux two names that came to one empty place
            // at once may both write it before either claims; Linux opens
            // and claims before any byte, above.)
            if let Err(clash) = std::fs::metadata(dst).and_then(|found| claim.claim_looked(&found))
            {
                if crate::claims::same_file_in_io(&clash).is_some() {
                    partial.disarm();
                }
                return Err(eyre::Report::new(clash));
            }
        }
        run_after_copy_fault_hook(dst).map_err(|e| eyre!("source: read error: {e}"))?;
        did_copy = true;
    }

    // Post-copy re-stat of the SAME handle: a file that changed size
    // while (or after) being read is not delivered under its manifest
    // header — the partial goes (the guard), the file is this sink's
    // failure, and the D7 retry pass re-lands it.
    let now = src_file
        .metadata()
        .map_err(|e| eyre!("source: cannot stat: {e}"))?
        .len();
    if now != header.size {
        return Err(eyre!(
            "{}",
            crate::remote::transfer::payload::changed_size_reason(header.size, now)
        ));
    }

    // Windows CopyFileEx preserves the source attributes, so a fresh copy of
    // a read-only source makes the destination read-only again after the
    // pre-copy preparation above. Clear that bit once more before replacing
    // named streams; apply_attributes below restores the exact source mask.
    // (A file this write made was not copied that way, and is new.)
    if did_copy && !made_here {
        crate::windows_metadata::prepare_destination(dst, header.windows_metadata.as_ref())?;
    }

    run_metadata_tail_fault_hook(dst)?;
    let windows_bytes =
        crate::windows_metadata::replace_streams(dst, header.windows_metadata.as_ref())?;

    if config.preserve_times {
        // The source's own time, to the fraction of a second it holds; the
        // header's whole second where that cannot be read — any second,
        // at and before 1970 too (TRANSFER_RULINGS T1).
        let fallback = Some(header_file_time(header.mtime_seconds));
        let ft = src_meta.modified().ok().or(fallback);
        if let Some(ft) = ft {
            #[cfg(all(unix, not(target_os = "macos")))]
            let opened = partial.held_file();
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            let opened: Option<&std::fs::File> = None;
            // Through the handle written where there is one, by the name
            // (a link there followed) where there is none; the modified
            // time alone either way.
            let stamped = match made.as_ref().or(resumed.as_ref()).or(opened) {
                Some(written) => written.set_modified(ft),
                None => std::fs::set_times(dst, std::fs::FileTimes::new().set_modified(ft)),
            };
            if let Err(e) = stamped {
                log::warn!("set mtime on {}: {}", dst.display(), e);
            }
        }
    }
    crate::windows_metadata::apply_attributes(dst, header.windows_metadata.as_ref())?;

    // cr-ecm15-1: what was written is delivered only if it is what stands
    // at the name. Another file put there while this one was being
    // written is kept, and this file did not land.
    // cr-ecm33-1: said as what it is: in a run that keeps what exists, the
    // name taken; in any other, a file put there while this one was written.
    if partial.no_longer_its_own() {
        return Err(eyre!(if config.ignore_existing {
            THE_NAME_IS_TAKEN
        } else {
            REPLACED_WHILE_WRITTEN
        }));
    }
    // cr-ecm20-4: and a resume is delivered only while what it wrote is
    // what the name holds, or a link there leads to it: a file renamed over
    // the name was given the copy's time, and the copy reported done — a
    // move's source then went.
    if let Some(written) = &resumed {
        // cr-ecm21-4: which file it wrote, or it is not delivered — an
        // identity that could not be read let the copy be acknowledged.
        let own = file_identity(
            &written
                .metadata()
                .with_context(|| format!("looking at the resume partial {}", dst.display()))?,
        );
        still_its_own(dst, own, config.ignore_existing)?;
    }
    partial.disarm();
    Ok(SinkOutcome::written(
        1,
        (if did_copy { header.size } else { 0 }).saturating_add(windows_bytes),
    ))
}

/// Stamp the metadata tail of a streamed receive through the already-open
/// destination descriptor: named streams and attributes stay path-based
/// (Windows ADS/attribute APIs here are not descriptor-based), while mtime
/// and — on Unix — permissions route through `file` instead of a by-path
/// reopen. Returns the named-stream bytes applied.
///
/// sf-3c (`docs/bench/sf3a-per-file-cost-2026-08-13/README.md` candidate
/// 2): the prior by-path `stamp_streamed_metadata` reopened `dst` purely
/// to set mtime, paying one extra `openat`+`close` per file. The caller
/// ([`FsTransferSink::write_file_stream`]) already proved every deferred
/// write landed (the `flush`/`into_std` ordering documented there) before
/// handing `file` to this function, so stamping through it cannot
/// reintroduce that race — it can only remove a redundant open.
fn stamp_streamed_metadata_via_handle(
    file: &std::fs::File,
    dst: &Path,
    header: &FileHeader,
    config: &FsSinkConfig,
) -> Result<u64> {
    run_metadata_tail_fault_hook(dst)?;
    let windows_bytes =
        crate::windows_metadata::replace_streams(dst, header.windows_metadata.as_ref())?;

    // TRANSFER_RULINGS T1: every time is stamped, the ones at and before
    // 1970 too — only positive seconds were, and a file of such a time
    // kept the time it was written, to be copied again by every run.
    if config.preserve_times {
        let ft = header_file_time(header.mtime_seconds);
        // Best-effort: cross-fs, root-owned, or ACL-protected
        // destinations can refuse mtime updates. Surface via
        // `log::warn!` so the failure is visible without making
        // it a hard transfer error. POST_REVIEW_FIXES §1.1.
        if let Err(e) = file.set_modified(ft) {
            log::warn!("set mtime on {}: {}", dst.display(), e);
        }
    }

    // Permissions arrive on the wire (Unix mode bits). Apply best-effort
    // through the retained handle (fchmod, `File::set_permissions`)
    // rather than a by-path reopen; ignore failures (cross-fs, root-owned
    // dst, etc.).
    #[cfg(unix)]
    if header.permissions != 0 {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(header.permissions)) {
            log::warn!("set permissions on {}: {}", dst.display(), e);
        }
    }
    #[cfg(not(unix))]
    let _ = header.permissions;
    crate::windows_metadata::apply_attributes(dst, header.windows_metadata.as_ref())?;
    Ok(windows_bytes)
}

/// The time a header's whole second stamps on a file: the start of that
/// second, before 1970 as after (TRANSFER_RULINGS T1) — the one conversion
/// read back, so the file stamped is compared as the source's second.
fn header_file_time(mtime_seconds: i64) -> SystemTime {
    crate::wire_metadata::system_time_of(mtime_seconds)
}

/// Read the local source timestamp at apply time so local copies retain the
/// precision that the second-granularity wire header cannot represent. The
/// header value remains a fallback when the source timestamp cannot be read.
fn source_file_mtime(source: &Path, fallback: Option<SystemTime>) -> Option<SystemTime> {
    std::fs::metadata(source)
        .and_then(|metadata| metadata.modified())
        .ok()
        .or(fallback)
}

/// Replace wire-derived tar timestamps with local source timestamps. An empty
/// source root is the transfer-session convention for a wire receive, which
/// must keep using the timestamp carried by its header.
fn restamp_local_tar_mtimes(src_root: &Path, files: &mut [super::tar_safety::ExtractedFile]) {
    if src_root.as_os_str().is_empty() {
        return;
    }
    for file in files {
        let source = match file.raw.as_deref() {
            Some(raw) => src_root.join(crate::raw_name::path_from_raw(raw)),
            None if file.rel.is_empty() => src_root.to_path_buf(),
            None => src_root.join(&file.rel),
        };
        file.mtime = source_file_mtime(&source, file.mtime);
    }
}

/// Extract an in-memory tar shard to the destination directory.
fn write_tar_shard_payload(
    src_root: &Path,
    dst_root: &Path,
    within: Option<&crate::copy::Within>,
    // batch-member-walk-uncached: the sink's containment cache, when each
    // member's check is to be its; `None` walks each place alone.
    containment: Option<&crate::path_safety::ContainedPathCache>,
    headers: &[FileHeader],
    data: &[u8],
    config: &FsSinkConfig,
    probe: Option<(
        &BoundSmallFileProbe,
        &str,
        std::time::Instant,
        std::time::Duration,
    )>,
) -> Result<SinkOutcome> {
    if config.dry_run {
        return Ok(SinkOutcome::written(headers.len(), 0));
    }

    // Two-phase extraction:
    //   1. Validate + parse the tar serially via the shared
    //      `tar_safety` helper. Tar is a sequential format — entries
    //      can't be read in parallel out of one Archive — and this
    //      is also where R5-F2 / R6-F1 / R6-F3 safety checks live.
    //   2. Write files to disk in parallel via rayon. Inode creation
    //      and write are the bottleneck for many-small-files shards;
    //      4–8 worker cores can saturate ZFS' inode pipeline.
    //
    // Empirically, sequential extraction was ~62 MiB/s on ZFS-on-HDD
    // for 10k × 4 KiB; parallel raises the disk's small-file ceiling
    // toward CPU-or-fs limits.
    use rayon::prelude::*;

    use super::tar_safety::{safe_extract_tar_shard, ExtractedFile, TarShardExtractOptions};

    let parse_started = probe.map(|_| std::time::Instant::now());
    let opts = TarShardExtractOptions::default();
    let mut extracted = safe_extract_tar_shard(data, headers.to_vec(), dst_root, &opts)?;

    // R47-F1: tar shards arriving on FsTransferSink::write_payload
    // (push-receive on the daemon flows through here too) only had
    // lexical safe_join inside safe_extract_tar_shard. A pre-
    // existing dst/link → /outside escape symlink would let an
    // entry path like `link/victim` write through the symlink.
    // Verify each extracted entry's destination against the
    // canonical root before writing.
    // TREE_FIDELITY slice 2: a member refused for what the destination holds
    // at its place — a link come there since the comparison — fails alone.
    let mut refused: Vec<(EntryName, eyre::Report)> = Vec::new();
    if let Some(canonical) = within.map(crate::copy::Within::path) {
        let mut kept = Vec::with_capacity(extracted.len());
        for f in extracted {
            before_a_writer_checks(dst_root, &f.rel);
            // batch-member-walk-uncached: through the sink's cache, by the
            // member's name — whose place is the one the extraction joined;
            // were it another, the member's own place is walked.
            let verified = match containment {
                Some(cache) => cache
                    .safe_join_contained_named_blocking(
                        canonical,
                        dst_root,
                        &f.rel,
                        f.raw.as_deref(),
                    )
                    .and_then(|place| {
                        if place == f.dest_path {
                            Ok(())
                        } else {
                            crate::path_safety::verify_contained(canonical, &f.dest_path)
                        }
                    }),
                None => crate::path_safety::verify_contained(canonical, &f.dest_path),
            };
            match verified {
                Ok(()) => kept.push(f),
                Err(error) => match entry_refused(dst_root, &f.rel, &error) {
                    Some(words) => refused.push((f.name(), eyre::Report::msg(words))),
                    None => {
                        return Err(error.wrap_err(format!(
                            "tar shard entry {:?} escapes destination root",
                            f.dest_path
                        )))
                    }
                },
            }
        }
        extracted = kept;
    } else {
        log::warn!(
            "write_tar_shard_payload at '{}' has no canonical root; \
             tar-shard receive falls back to lexical-only path \
             checks (R47-F1 escape protection unavailable)",
            dst_root.display()
        );
    }

    // Honor the sink's preserve_times toggle by stripping mtimes that
    // the helper would otherwise apply. Permissions are best-effort
    // either way (matches the historical FsTransferSink policy).
    // cr-ecm14-2: whether a member is created, or fails if its name is taken.
    // TRANSFER_RULINGS T2 (a later retry): and, member by member, so is one
    // a retry's diff found the place of empty (`Claimer::must_make`).
    let new_only = config.ignore_existing;
    // resume-linked-dest-writers: and under `--resume`, a member whose
    // destination has a second name is not written through it.
    let resume = config.resume;
    // TRANSFER_RULINGS T2: and each member claims what it opens.
    let claims = config.claims.as_ref();
    if config.preserve_times {
        restamp_local_tar_mtimes(src_root, &mut extracted);
    } else {
        for f in &mut extracted {
            f.mtime = None;
        }
    }

    let parse_validate = parse_started.map(|started| started.elapsed());

    // Write in parallel. Each closure does its own create_dir_all +
    // write + best-effort mtime/permission application — same policy as
    // `tar_safety::write_extracted_file` but inlined so we can return
    // per-file byte counts for the SinkOutcome. Each member carries its
    // own result: a member the destination refuses is that member's
    // failure, not the shard's (audit-17). Each worker also takes its own
    // member's verdict through the shared classifier before handing the
    // member on (cr-pfc3-2) — inside the closure is the only place the
    // destination is still in the state that write saw.
    if probe.is_none() {
        let mut results: Vec<(EntryName, ClassifiedMember<()>)> = extracted
            .into_par_iter()
            .map(|f: ExtractedFile| {
                let claim = crate::claims::Claimer::new(claims, &f.rel, f.raw.as_deref());
                let written = write_shard_member(&f, new_only, resume, within, &claim)
                    .map(|bytes| (bytes, ()));
                let member = classify_shard_member(dst_root, &f.rel, written);
                (f.into_name(), member)
            })
            .collect();
        results.extend(refused_members(refused));
        return fold_shard_member_results(results, |()| {});
    }

    type MemberSample = (
        std::time::Duration,
        std::time::Duration,
        std::time::Duration,
        std::time::Duration,
        std::time::Duration,
        std::time::Duration,
    );
    let members_started = probe.map(|_| std::time::Instant::now());
    let mut results: Vec<(EntryName, ClassifiedMember<MemberSample>)> = extracted
        .into_par_iter()
        .map(|f: ExtractedFile| {
            let written = (|| -> std::result::Result<(u64, MemberSample), FailedWrite> {
                use std::io::Write as _;

                let total_started = std::time::Instant::now();
                let mkdir_started = std::time::Instant::now();
                if let Some(parent) = f.dest_path.parent() {
                    // Mend 4: said as what happened, by its type.
                    crate::copy::create_dirs_within(parent, within).map_err(|error| {
                        eyre::Report::new(
                            crate::remote::transfer::faulted_path::DestinationNotMade::new(
                                parent, error,
                            ),
                        )
                    })?;
                }
                let mkdir = mkdir_started.elapsed();

                let claim = crate::claims::Claimer::new(claims, &f.rel, f.raw.as_deref());
                let new_only = new_only || claim.must_make();
                prepare_to_write(&f.dest_path, f.windows_metadata.as_ref(), new_only)?;

                let open_started = std::time::Instant::now();
                let mut file = create_to_write(&f.dest_path, new_only, resume, within, &claim)
                    .map_err(|error| creation_failed(&f.dest_path, error, new_only))?;
                // cr-ecm19-2: which file it made, in any run.
                let own = file.metadata().ok().as_ref().and_then(file_identity);
                let open = open_started.elapsed();
                // cr-win-1: the target is overwritten from here; any
                // failure settles it (same as `write_shard_member`).
                let write_started = std::time::Instant::now();
                let wrote = file
                    .write_all(&f.contents)
                    .with_context(|| format!("write {}", f.dest_path.display()));
                let write = write_started.elapsed();
                // cr-ecm17-5: the close is timed where it happens — before
                // the tail where the handle is not kept for it, after the
                // tail where it is (Unix). Timing the hand-over alone read
                // as a close of nothing.
                let closing_started = std::time::Instant::now();
                let mut held = keep_for_the_tail(file);
                let closing = closing_started.elapsed();
                let metadata_started = std::time::Instant::now();
                let landed = wrote
                    .and_then(|()| stamp_shard_member_metadata(&f, held.as_ref()))
                    .and_then(|bytes| still_its_own(&f.dest_path, own, new_only).map(|()| bytes));
                let metadata = metadata_started.elapsed();
                let windows_bytes = landed.map_err(|error| {
                    discard_failed_member(&f, within, error, held.take(), own, &claim)
                })?;
                let close_started = std::time::Instant::now();
                drop(held);
                let close = closing + close_started.elapsed();
                Ok((
                    f.size.saturating_add(windows_bytes),
                    (mkdir, open, write, close, metadata, total_started.elapsed()),
                ))
            })();
            // Same worker-time classification as the probe-less path
            // above (cr-pfc3-2): this closure is where the error exists.
            let member = classify_shard_member(dst_root, &f.rel, written);
            (f.into_name(), member)
        })
        .collect();
    results.extend(refused_members(refused));
    let member_parallel_wall = members_started.map(|started| started.elapsed());

    let mut member_timings = MemberTimingReport::default();
    let outcome =
        fold_shard_member_results(results, |(mkdir, open, write, close, metadata, total)| {
            member_timings.record(mkdir, open, write, close, metadata, total);
        })?;

    if let Some((probe, shard_id, started, blocking_pool_wait)) = probe {
        probe.note_shard_sink(
            shard_id.to_owned(),
            probe.carrier(),
            headers.len(),
            data.len() as u64,
            started,
            blocking_pool_wait,
            parse_validate.unwrap_or_default(),
            member_parallel_wall.unwrap_or_default(),
            started.elapsed(),
            member_timings,
        );
    }

    Ok(outcome)
}

/// Write one tar-shard member: its own parent directory, its contents,
/// then the metadata tail. Every failure here concerns exactly this
/// member — the shard's structural parse and its containment checks
/// already ran, serially, before any member was written.
fn write_shard_member(
    file: &super::tar_safety::ExtractedFile,
    new_only: bool,
    resume: bool,
    within: Option<&crate::copy::Within>,
    claim: &crate::claims::Claimer,
) -> std::result::Result<u64, FailedWrite> {
    // TRANSFER_RULINGS T2 (a later retry): a member a retry's diff found the
    // place of empty is made, as under `--ignore-existing`.
    let new_only = new_only || claim.must_make();
    if let Some(parent) = file.dest_path.parent() {
        // Mend 4: said as what happened, by its type.
        crate::copy::create_dirs_within(parent, within).map_err(|error| {
            eyre::Report::new(
                crate::remote::transfer::faulted_path::DestinationNotMade::new(parent, error),
            )
        })?;
    }
    prepare_to_write(&file.dest_path, file.windows_metadata.as_ref(), new_only)?;
    // cr-ecm14-2: a run that keeps what exists creates, or fails — and a
    // name it could not take is not its to settle.
    let mut target = create_to_write(&file.dest_path, new_only, resume, within, claim)
        .map_err(|error| creation_failed(&file.dest_path, error, new_only))?;
    // cr-ecm19-2: which file it made, in any run.
    let own = target.metadata().ok().as_ref().and_then(file_identity);
    run_after_claim_hook(&file.dest_path);
    // cr-win-1: the target is overwritten from here, so any failure
    // settles it — a member whose bytes landed but whose tail failed must
    // not pass for a finished copy.
    //
    // cr-ecm16-2: its time and mode go through the handle it was written
    // through, and it lands only while the file this write made stands at
    // its name. They were set by the name, after the handle was closed: a
    // file moved over it meanwhile took this member's mode, and a failure
    // removed it.
    use std::io::Write as _;
    let wrote = target
        .write_all(&file.contents)
        .with_context(|| format!("write {}", file.dest_path.display()));
    let held = keep_for_the_tail(target);
    wrote
        .and_then(|()| stamp_shard_member_metadata(file, held.as_ref()))
        .and_then(|bytes| still_its_own(&file.dest_path, own, new_only).map(|()| bytes))
        .map(|windows_bytes| file.size.saturating_add(windows_bytes))
        .map_err(|error| discard_failed_member(file, within, error, held, own, claim))
}

/// Settle a shard member that failed after its target was created
/// (cr-win-1) — only while the file this write made stands there
/// (cr-ecm16-2).
fn discard_failed_member(
    file: &super::tar_safety::ExtractedFile,
    within: Option<&crate::copy::Within>,
    error: eyre::Report,
    held: Option<std::fs::File>,
    made: Option<(u64, u64)>,
    claim: &crate::claims::Claimer,
) -> FailedWrite {
    FailedWrite::settled(
        error,
        settle_own_target(&file.dest_path, within, held, file.size, made, claim),
    )
}

/// Stamp a written shard member's metadata tail: named streams, mtime,
/// Unix permissions, attributes. Returns the named-stream bytes applied.
/// Shared by both rayon writers so the probed path measures exactly the
/// work the probe-less path does. The time and mode go through `held`,
/// the handle the member was written through, when there is one
/// (cr-ecm16-2); by the name otherwise.
fn stamp_shard_member_metadata(
    file: &super::tar_safety::ExtractedFile,
    held: Option<&std::fs::File>,
) -> Result<u64> {
    run_metadata_tail_fault_hook(&file.dest_path)?;
    let windows_bytes =
        crate::windows_metadata::replace_streams(&file.dest_path, file.windows_metadata.as_ref())?;
    if let Some(ft) = file.mtime {
        let stamped = match held {
            Some(held) => held.set_modified(ft),
            None => std::fs::set_times(&file.dest_path, std::fs::FileTimes::new().set_modified(ft)),
        };
        if let Err(e) = stamped {
            log::warn!("set mtime on {}: {}", file.dest_path.display(), e);
        }
    }
    #[cfg(unix)]
    if let Some(perms) = file.permissions {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(perms);
        let set = match held {
            Some(held) => held.set_permissions(mode),
            None => std::fs::set_permissions(&file.dest_path, mode),
        };
        if let Err(e) = set {
            log::warn!("set permissions on {}: {}", file.dest_path.display(), e);
        }
    }
    crate::windows_metadata::apply_attributes(&file.dest_path, file.windows_metadata.as_ref())?;
    Ok(windows_bytes)
}

/// Fold one shard's already-classified member results into that shard's
/// outcome.
///
/// A member failure [`classify_shard_member`] read as that member's own
/// is recorded and the shard keeps every other member — audit-17: one
/// filename the destination filesystem rejected used to abort an ~88k-entry
/// copy from inside the parallel-write closure. A failure the cr-pfc2-1 /
/// cr-pfc3-1 classifier read as root-wide or volume-level returns `Err`
/// and stays session-fatal, exactly as on the single-file paths;
/// structural tar and containment failures never reach here at all,
/// having already short-circuited the whole shard above.
///
/// This fold takes no destination root on purpose (cr-pfc3-2): every
/// verdict was decided in the worker, at the moment its error existed,
/// and re-deriving one here would judge the destination as it is after
/// all the workers finished. With no root in hand the deferred
/// classification cannot be reintroduced.
///
/// `record_sample` receives each landed member's observation payload
/// (`()` where nothing is observed), so the probed writer folds its
/// timings through the same pass.
/// TREE_FIDELITY slice 2: the members a writer's check refused
/// ([`entry_refused`]), each its own failure — nothing of it written.
fn refused_members<S>(
    refused: Vec<(EntryName, eyre::Report)>,
) -> impl Iterator<Item = (EntryName, ClassifiedMember<S>)> {
    refused.into_iter().map(|(rel, error)| {
        (
            rel,
            ClassifiedMember::Contained {
                error,
                removed: false,
            },
        )
    })
}

pub(super) fn fold_shard_member_results<S, N: Into<EntryName>>(
    results: Vec<(N, ClassifiedMember<S>)>,
    mut record_sample: impl FnMut(S),
) -> Result<SinkOutcome> {
    let mut outcome = SinkOutcome::default();
    for (relative_path, member) in results {
        let relative_path: EntryName = relative_path.into();
        match member {
            ClassifiedMember::Written(bytes, sample) => {
                outcome.files_written += 1;
                outcome.bytes_written = outcome.bytes_written.saturating_add(bytes);
                record_sample(sample);
            }
            ClassifiedMember::Fatal(error) => return Err(error),
            ClassifiedMember::Contained { error, .. }
                if crate::claims::same_file_of(&error).is_some() =>
            {
                if let Some(clash) = crate::claims::same_file_of(&error) {
                    outcome.record_clash(clash);
                }
            }
            ClassifiedMember::Contained { error, removed } => {
                if removed {
                    outcome.mark_removed_incomplete(relative_path.clone());
                }
                let left = leaves_in_place(&error);
                outcome.record_failure_as(
                    relative_path,
                    format!("{error:#}"),
                    Some(left),
                    false,
                    crate::generated::ManifestEntryKind::File,
                )
            }
        }
    }
    Ok(outcome)
}

/// Resume protocol: resolve one resume record's destination. Kept apart
/// from the patch and finalize helpers because a path-safety failure is a
/// protocol violation that must stay session-fatal, while the write it
/// guards is one file's business.
async fn resolve_resume_destination(
    containment: &crate::path_safety::ContainedPathCache,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    relative_path: &str,
    raw: Option<&[u8]>,
    record: &str,
) -> Result<PathBuf> {
    // R46-F3: contained resolve when canonical root is available. sf-3d:
    // through the session cache, so a resumed file's block and completion
    // records share one parent proof instead of walking twice each.
    match canonical_dst_root {
        Some(canonical) => containment
            .safe_join_contained_named(canonical, dst_root, relative_path, raw)
            .await
            .with_context(|| format!("validating {record} path {relative_path:?}")),
        None => crate::path_safety::safe_join_named(dst_root, relative_path, raw)
            .with_context(|| format!("validating {record} path {relative_path:?}")),
    }
}

/// cr-ecm21-4: a block written through the handle the resume's hold holds,
/// at its offset — never by the name: what stands there now is not this
/// write's to touch, and whether the file was delivered is the
/// completion's to judge (cr-ecm20-1).
async fn patch_held_block(
    file: std::fs::File,
    dst: &Path,
    offset: u64,
    bytes: Vec<u8>,
) -> Result<SinkOutcome> {
    let bytes_len = bytes.len() as u64;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::{Seek as _, Write as _};
        let mut file = file;
        file.seek(std::io::SeekFrom::Start(offset))?;
        file.write_all(&bytes)
    })
    .await
    .context("sink worker panicked")?
    .with_context(|| format!("writing block to {}", dst.display()))?;
    Ok(SinkOutcome::written(0, bytes_len))
}

/// Resume protocol: overwrite a block of an existing file at the given offset
/// — by its name, where no hold holds the file (elsewhere than Unix).
async fn patch_file_block(dst: &Path, offset: u64, bytes: Vec<u8>) -> Result<SinkOutcome> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let bytes_len = bytes.len() as u64;
    // Resume blocks patch existing files at offset; we want to create
    // if missing but never truncate (subsequent block records share
    // the file).
    // cr-ecm19-4: a partial a block write makes is made private (600).
    let mut block = tokio::fs::OpenOptions::new();
    block.write(true).create(true).truncate(false);
    #[cfg(unix)]
    block.mode(0o600);
    let mut file = block
        .open(dst)
        .await
        .with_context(|| format!("opening {} for block write", dst.display()))?;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .with_context(|| format!("seeking {} to offset {}", dst.display(), offset))?;
    file.write_all(&bytes)
        .await
        .with_context(|| format!("writing block to {}", dst.display()))?;
    // tokio::fs::File buffers writes and performs them on the blocking
    // pool in the background — `write_all` returning does NOT mean the
    // bytes reached the OS. Without this flush an acknowledged block can
    // land arbitrarily late (or race the finalization truncate, which
    // runs on a separate handle) — observed as the otp-7b-2 flake where
    // a faulted session's already-applied block was missing from the
    // partial under full-suite load. Flush before reporting the write
    // done, so "record applied" means the OS has the bytes.
    file.flush()
        .await
        .with_context(|| format!("flushing block write to {}", dst.display()))?;
    // Resume blocks patch in-place; finalization counts the file.
    Ok(SinkOutcome::written(0, bytes_len))
}

/// Stamp the metadata tail of a resume completion through the descriptor
/// the truncation already holds: named streams and attributes stay
/// path-based (no handle-based Windows ADS/attribute API exists), while
/// mtime and — on Unix — permissions route through `file`. Returns the
/// named-stream bytes applied.
///
/// The sf-3c treatment applied to the resume-completion path: the prior
/// code dropped the truncation handle and re-addressed `dst` by path for
/// both stamps. `sync_all` on the caller's handle is strictly stronger
/// than the flush sf-3c relies on, and `into_std` waits on the same
/// in-flight-completion check, so stamping through the handle cannot
/// reintroduce the deferred-write mtime race — no write happens after it.
fn stamp_resumed_metadata_via_handle(
    file: &std::fs::File,
    dst: &Path,
    mtime_seconds: i64,
    permissions: u32,
    windows_metadata: Option<&crate::generated::WindowsFileMetadata>,
) -> Result<u64> {
    run_metadata_tail_fault_hook(dst)?;
    let windows_bytes = crate::windows_metadata::replace_streams(dst, windows_metadata)?;
    // TRANSFER_RULINGS T1: any second, at and before 1970 too.
    {
        let ft = header_file_time(mtime_seconds);
        // Best-effort, same as the streamed path: cross-fs, root-owned or
        // ACL-protected destinations can refuse the update.
        if let Err(e) = file.set_modified(ft) {
            log::warn!("set mtime on {}: {}", dst.display(), e);
        }
    }
    #[cfg(unix)]
    if permissions != 0 {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(permissions)) {
            log::warn!("set permissions on {}: {}", dst.display(), e);
        }
    }
    #[cfg(not(unix))]
    let _ = permissions;
    crate::windows_metadata::apply_attributes(dst, windows_metadata)?;
    Ok(windows_bytes)
}

// ---------------------------------------------------------------------------
// DataPlaneSink — TCP data plane writer
// ---------------------------------------------------------------------------

/// Writes payloads to a remote daemon via the TCP data plane binary protocol.
///
/// Each instance wraps a single TCP stream (DataPlaneSession). For multi-stream
/// transfers, the pipeline executor creates multiple DataPlaneSink instances.
///
/// Its outcomes describe TRANSMISSION, not landing: this end sends bytes and
/// cannot know whether the destination wrote them, so a clean outcome here
/// carries the payload's planned sizes and never a `FileFailure`. Only the
/// destination scores per-file failures, and the initiator learns them from
/// the closing `TransferSummary` — where `source_send_half` reconciles this
/// end's optimistic file and byte lanes (pfc-4, cr-pfc2-2).
pub struct DataPlaneSink<P: Probe = NoProbe> {
    session: tokio::sync::Mutex<DataPlaneSession<P>>,
    source: Arc<dyn TransferSource>,
    dst_root: PathBuf,
}

impl<P: Probe> DataPlaneSink<P> {
    pub fn new(
        session: DataPlaneSession<P>,
        source: Arc<dyn TransferSource>,
        dst_root: PathBuf,
    ) -> Self {
        Self {
            session: tokio::sync::Mutex::new(session),
            source,
            dst_root,
        }
    }
}

#[async_trait]
impl<P: Probe> TransferSink for DataPlaneSink<P> {
    async fn write_payload(&self, payload: PreparedPayload) -> Result<SinkOutcome> {
        let mut session = self.session.lock().await;
        match payload {
            // ssc-4 (D-E): the source could not prepare the file — a SKIP
            // record in the record's place, recorded on this lane so no
            // completion is reported for it.
            PreparedPayload::Skipped(failure) => {
                session
                    .send_skip(&failure.name(), &failure.reason)
                    .await
                    .context("sending skip for an unprepared file")?;
                Ok(SinkOutcome::failed(failure.name(), failure.reason))
            }
            PreparedPayload::File(header) => {
                let size = header
                    .size
                    .saturating_add(crate::windows_metadata::payload_bytes(&header));
                // otp-7b-2: name the file structurally on failure, so a
                // mid-record fault reaches the end-of-operation summary.
                let sent = session
                    .send_file(self.source.clone(), &header)
                    .await
                    .with_context(|| format!("sending {}", header.relative_path))
                    .map_err(|e| {
                        e.wrap_err(crate::remote::transfer::faulted_path::FaultedPath(
                            header.relative_path.clone(),
                        ))
                    })?;
                match sent {
                    FileSendOutcome::Sent => Ok(SinkOutcome::written(1, size)),
                    // Contract v7: a SKIP went out in the record's place.
                    // This end's lane records it as the file's failure so
                    // no completion is reported for it; the destination's
                    // summary is the authoritative report.
                    FileSendOutcome::Skipped(reason) => {
                        Ok(SinkOutcome::failed(EntryName::of_header(&header), reason))
                    }
                    // ssc-3: the record went out and was closed FAILED;
                    // same accounting — the destination discarded it.
                    FileSendOutcome::Retracted(reason) => {
                        Ok(SinkOutcome::failed(EntryName::of_header(&header), reason))
                    }
                }
            }
            PreparedPayload::TarShard {
                headers,
                data,
                skipped,
            } => {
                // ssc-2: skipped members go out as SKIP records before the
                // shard record (see the in-stream twin in
                // `send_payload_records`); this lane records them as
                // failures so no completion is reported for them.
                for failure in &skipped {
                    session
                        .send_skip(&failure.name(), &failure.reason)
                        .await
                        .context("sending tar shard member skip")?;
                }
                // One per-payload outcome, built by `record_failure` so its
                // per-path identity survives (`merge` deliberately drops
                // `failed_paths`, which would make `file_failed` answer
                // true for the healthy members too).
                let mut outcome = if headers.is_empty() {
                    SinkOutcome::default()
                } else {
                    let bytes: u64 = headers
                        .iter()
                        .map(|header| {
                            header
                                .size
                                .saturating_add(crate::windows_metadata::payload_bytes(header))
                        })
                        .sum();
                    let count = headers.len();
                    session
                        .send_prepared_tar_shard(headers, &data)
                        .await
                        .context("sending tar shard")?;
                    SinkOutcome::written(count, bytes)
                };
                for failure in skipped {
                    outcome.record_failure(failure.name(), failure.reason);
                }
                Ok(outcome)
            }
            // Resume payloads can't be relayed without a reverse-resume
            // protocol on the next hop. Reject explicitly.
            PreparedPayload::FileBlock { .. } | PreparedPayload::FileBlockComplete { .. } => {
                eyre::bail!("DataPlaneSink does not relay resume-block payloads")
            }
            // otp-7b: one resume-flagged file's whole block phase. The
            // session lock is held across the record, so every BLOCK and
            // the closing BLOCK_COMPLETE ride THIS socket in order —
            // the same strict serialization the in-stream carrier gets
            // from its single control lane. The complete record carries
            // mtime+perms from the manifest header so a zero-block
            // resume still stamps metadata at the destination.
            PreparedPayload::ResumeFile { header, plan } => {
                use crate::remote::transfer::resume_diff::ResumeSend;
                let path = header.relative_path.clone();
                let name = EntryName::of_header(&header);
                let record = async {
                    // TRANSFER_RULINGS T3: the comparing ended before this
                    // record (the session's send half compared the
                    // destination's hashes a window at a time, and nothing
                    // of the file was sent meanwhile — so no long silent
                    // scan rides this socket). cr-ssc1-4 (contract v7, the
                    // in-stream carrier's rule): a source that could not
                    // open or read the file skips it before any BLOCK goes
                    // out — a SKIP record and a failed-file outcome, never a
                    // pipeline failure.
                    let mut diff = match plan.take() {
                        Some(ResumeSend::Compared(diff)) => diff,
                        Some(ResumeSend::Skipped(reason)) => {
                            session
                                .send_skip(&name, &reason)
                                .await
                                .context("sending resume skip record")?;
                            return Ok(SinkOutcome::failed(&name, reason));
                        }
                        None => eyre::bail!(
                            "the resume plan for '{}' was taken twice",
                            header.relative_path
                        ),
                    };
                    diff.send_rest_in(
                        crate::remote::transfer::resume_diff::RESUME_REST_PIECE_DATA_PLANE,
                    );
                    let mut bytes_written: u64 = 0;
                    // ssc-3 (A10): a source read error or short read
                    // mid-diff closes the record FAILED (the destination
                    // leaves the partial unstamped and reports the file)
                    // instead of ending the session; the diff's errors are
                    // `source:`-prefixed by construction.
                    let mut failed: Option<String> = None;
                    // TRANSFER_RULINGS T3: the next piece is read while this
                    // one is sent, as a file record's body is.
                    let mut spare = Vec::new();
                    let mut current = diff.next_into(Vec::new()).await;
                    loop {
                        match current {
                            Ok(Some((offset, bytes))) => {
                                let (sent, next) = tokio::join!(
                                    session.send_block(&name, offset, &bytes),
                                    diff.next_into(std::mem::take(&mut spare)),
                                );
                                sent.context("sending resume block")?;
                                bytes_written += bytes.len() as u64;
                                spare = bytes;
                                current = next;
                            }
                            Ok(None) => break,
                            Err(err) => {
                                failed = Some(err.to_string());
                                break;
                            }
                        }
                    }
                    let ok = failed.is_none();
                    session
                        .send_block_complete(
                            &name,
                            header.size,
                            header.mtime_seconds,
                            header.permissions,
                            header.windows_metadata.as_ref(),
                            ok,
                            failed.as_deref().unwrap_or(""),
                        )
                        .await
                        .context("sending resume block complete")?;
                    if let Some(reason) = failed {
                        return Ok(SinkOutcome::failed(&name, reason));
                    }
                    Ok(SinkOutcome::written(
                        1,
                        bytes_written
                            .saturating_add(crate::windows_metadata::payload_bytes(&header)),
                    ))
                }
                .await;
                // otp-7b-2: any failure inside the record names its file
                // structurally (the end-of-operation summary's identity).
                record.map_err(|e: eyre::Report| {
                    e.wrap_err(crate::remote::transfer::faulted_path::FaultedPath(path))
                })
            }
        }
    }

    /// Relay case (contract v7): bytes arrive from an upstream record
    /// (e.g. a DataPlaneSource during a remote→remote transfer) and are
    /// forwarded to the next hop as one downstream FILE record whose
    /// terminator is the upstream one — a contained failure upstream
    /// propagates as a contained failure downstream, never as a
    /// desynchronised partial. The session lock is held for the record's
    /// duration so its chunks and status ride one socket in order.
    async fn begin_record<'a>(&'a self, header: &FileHeader) -> Result<Box<dyn RecordWriter + 'a>> {
        let mut session = self.session.lock().await;
        session
            .begin_file_record(header)
            .await
            .with_context(|| format!("relaying {}", header.relative_path))?;
        Ok(Box::new(DataPlaneRecordWriter {
            session,
            header: header.clone(),
            written: 0,
        }))
    }

    async fn finish(&self) -> Result<()> {
        let mut session = self.session.lock().await;
        session.finish().await
    }

    fn root(&self) -> &Path {
        &self.dst_root
    }
}

// ---------------------------------------------------------------------------
// NullSink — discard data, count bytes (for benchmarking)
// ---------------------------------------------------------------------------

/// Discards all payload data, counting files and bytes.
///
/// Useful for benchmarking source + network throughput without destination
/// I/O as a bottleneck. The pipeline still prepares payloads (reading source
/// files, building tar shards) so this measures everything except the write.
/// The relay's [`RecordWriter`]: forwards chunks and the terminator to
/// the downstream FILE record it announced at `begin_record`.
struct DataPlaneRecordWriter<'a, P: Probe> {
    session: tokio::sync::MutexGuard<'a, DataPlaneSession<P>>,
    header: FileHeader,
    written: u64,
}

#[async_trait]
impl<P: Probe> RecordWriter for DataPlaneRecordWriter<'_, P> {
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.session
            .write_file_chunk(bytes)
            .await
            .with_context(|| format!("relaying {}", self.header.relative_path))?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn written(&self) -> u64 {
        self.written
    }

    async fn commit(mut self: Box<Self>) -> Result<SinkOutcome> {
        self.session
            .end_file_record(true, "")
            .await
            .with_context(|| format!("relaying {}", self.header.relative_path))?;
        Ok(SinkOutcome::written(
            1,
            self.header
                .size
                .saturating_add(crate::windows_metadata::payload_bytes(&self.header)),
        ))
    }

    async fn abort(mut self: Box<Self>, reason: &str) -> Result<SinkOutcome> {
        self.session
            .end_file_record(false, reason)
            .await
            .with_context(|| format!("relaying {}", self.header.relative_path))?;
        Ok(SinkOutcome::failed(
            EntryName::of_header(&self.header),
            reason,
        ))
    }
}

/// [`NullSink`]'s [`RecordWriter`]: counts only.
struct NullRecordWriter {
    header: FileHeader,
    written: u64,
}

#[async_trait]
impl RecordWriter for NullRecordWriter {
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.written += bytes.len() as u64;
        Ok(())
    }

    async fn write_from(
        &mut self,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<u64> {
        use crate::remote::transfer::data_plane::{
            copy_stream_double_buffered, RECEIVE_CHUNK_SIZE,
        };
        let mut sink = tokio::io::sink();
        // --null benchmark: bytes never land on user disk; do not
        // advance a daemon-side progress counter for these drains.
        let n = copy_stream_double_buffered(reader, &mut sink, RECEIVE_CHUNK_SIZE, None)
            .await
            .with_context(|| format!("draining {} (null sink)", self.header.relative_path))?;
        self.written += n;
        Ok(n)
    }

    fn written(&self) -> u64 {
        self.written
    }

    async fn commit(self: Box<Self>) -> Result<SinkOutcome> {
        Ok(SinkOutcome::written(1, self.written))
    }

    async fn abort(self: Box<Self>, reason: &str) -> Result<SinkOutcome> {
        Ok(SinkOutcome::failed(
            EntryName::of_header(&self.header),
            reason,
        ))
    }
}

pub struct NullSink {
    label: PathBuf,
}

impl Default for NullSink {
    fn default() -> Self {
        Self {
            label: PathBuf::from("/dev/null"),
        }
    }
}

impl NullSink {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl TransferSink for NullSink {
    async fn write_payload(&self, payload: PreparedPayload) -> Result<SinkOutcome> {
        match payload {
            PreparedPayload::File(header) => Ok(SinkOutcome::written(
                1,
                header
                    .size
                    .saturating_add(crate::windows_metadata::payload_bytes(&header)),
            )),
            PreparedPayload::TarShard {
                headers,
                data,
                skipped,
            } => {
                let mut outcome = SinkOutcome::written(
                    headers.len(),
                    (data.len() as u64).saturating_add(
                        headers
                            .iter()
                            .map(crate::windows_metadata::payload_bytes)
                            .sum(),
                    ),
                );
                for failure in skipped {
                    outcome.record_failure(failure.name(), failure.reason);
                }
                Ok(outcome)
            }
            PreparedPayload::FileBlock { bytes, .. } => {
                Ok(SinkOutcome::written(0, bytes.len() as u64))
            }
            PreparedPayload::FileBlockComplete { .. } => Ok(SinkOutcome::default()),
            // Send-side composite (otp-7b); the receive path this sink
            // benchmarks never produces it.
            PreparedPayload::ResumeFile { .. } => {
                eyre::bail!("NullSink does not consume composite ResumeFile payloads")
            }
            // ssc-4: counted as the failure it is.
            PreparedPayload::Skipped(failure) => {
                Ok(SinkOutcome::failed(failure.name(), failure.reason))
            }
        }
    }

    /// Drain the wire so the protocol stream stays aligned, then count
    /// the bytes. Lets `--null` benchmark the receive path end-to-end
    /// without paying for disk writes.
    async fn begin_record<'a>(&'a self, header: &FileHeader) -> Result<Box<dyn RecordWriter + 'a>> {
        Ok(Box::new(NullRecordWriter {
            header: header.clone(),
            written: 0,
        }))
    }

    fn root(&self) -> &Path {
        &self.label
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::entry_name::EntryName;

    /// cr-ecm34-5: a failure keeps whether it left its copy across the
    /// wire (contract 30), as it keeps its name's bytes.
    #[test]
    fn a_failure_keeps_its_disposition_across_the_wire() {
        let mut outcome = SinkOutcome::default();
        outcome.record_failure_leaving("r.bin", Some(b"r\xff.bin".to_vec()), "left", true);
        outcome.record_failure("s.bin", "source: cannot open");
        let back: Vec<FileFailure> = outcome
            .failures
            .iter()
            .map(|failure| FileFailure::from_wire(&failure.to_wire()))
            .collect();
        assert!(back[0].left_in_place);
        assert_eq!(
            back[0].raw_relative_path.as_deref(),
            Some(&b"r\xff.bin"[..])
        );
        assert!(!back[1].left_in_place);
    }

    /// D-2026-11-24-1 (cr-ecm33-5): whether a failure left this run's copy
    /// in place is said by the flag its maker sets, never read from words:
    /// a failure whose path and reason both hold the very sentence is not
    /// left in place; one made with [`LeftInPlace`] on its error — under
    /// further context, or inside an I/O error — is. Read from the words,
    /// an untouched destination was counted left in place.
    #[test]
    fn left_in_place_is_said_by_its_flag_never_by_its_words() {
        let mut outcome = SinkOutcome::default();
        outcome.record_failure(
            format!("{INCOMPLETE_LEFT_IN_PLACE}.bin"),
            format!("source: cannot open {INCOMPLETE_LEFT_IN_PLACE}.bin"),
        );
        assert!(
            outcome.wire_left_in_place().0.is_empty(),
            "words say nothing"
        );
        assert!(!outcome.failures[0].left_in_place);

        let wrapped = eyre::eyre!("a write failed")
            .wrap_err(LeftInPlace("left".into()))
            .wrap_err("resume copy r.bin");
        assert!(leaves_in_place(&wrapped), "under further context");
        let inside = eyre::Report::new(std::io::Error::other(LeftInPlace("left".into())))
            .wrap_err("making the file");
        assert!(leaves_in_place(&inside), "inside an I/O error");
        assert!(!leaves_in_place(&eyre::eyre!(
            "{INCOMPLETE_LEFT_IN_PLACE}: words alone"
        )));
        let tmp = tempdir().unwrap();
        let failed = per_file_failure(tmp.path(), "r.bin", wrapped).unwrap();
        assert_eq!(failed.wire_left_in_place().0, ["r.bin"]);
        assert!(failed.failures[0].left_in_place);
    }

    /// JOB_LOGS review cr-jl4fix2-1: a left-in-place status belongs to the
    /// entry that failed, by its bytes when its name is not its text.
    #[test]
    fn left_in_place_status_follows_the_entrys_own_bytes() {
        let reason = format!("write failed: {INCOMPLETE_LEFT_IN_PLACE}");
        let mut outcome = SinkOutcome::default();
        // Recorded with its bytes: the raw set, not the text set.
        outcome.record_failure_leaving(
            "dup\u{FFFD}",
            Some(b"dup\xff".to_vec()),
            reason.clone(),
            true,
        );
        // manifest-key-display-text: a write site records its failure by
        // the entry's exact name — its bytes with it — and nothing names it
        // again afterwards.
        outcome.record_failure_leaving(
            "own\u{FFFD}",
            Some(b"own\xfe".to_vec()),
            reason.clone(),
            true,
        );
        outcome.record_failure_leaving("plain.txt", None, reason, true);
        let named = outcome;
        let (text, _) = named.wire_left_in_place();
        let (raw, truncated) = named.wire_left_in_place_raw();
        assert_eq!(text, ["plain.txt"]);
        assert_eq!(raw, [b"dup\xff".to_vec(), b"own\xfe".to_vec()]);
        assert!(!truncated);
        assert_eq!(
            named
                .failures
                .iter()
                .find(|failure| failure.relative_path == "own\u{FFFD}")
                .and_then(|failure| failure.raw_relative_path.as_deref()),
            Some(&b"own\xfe"[..]),
            "the failure itself is named too"
        );
        // Merged like the text set.
        let mut whole = SinkOutcome::default();
        whole.merge_failures(&named);
        assert_eq!(whole.wire_left_in_place_raw().0.len(), 2);
    }
    use tempfile::tempdir;

    fn make_file_header(rel: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: rel.to_string(),
            size,
            mtime_seconds: 0,
            permissions: 0o644,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    /// Installs an after-source-open hook for every source path under
    /// `prefix` and removes it on drop (parallel tests never see each
    /// other's).
    struct HookGuard(PathBuf);

    impl HookGuard {
        fn install(prefix: &Path, hook: impl Fn(&Path) + Send + Sync + 'static) -> Self {
            AFTER_SOURCE_OPEN_HOOKS
                .lock()
                .unwrap()
                .push((prefix.to_path_buf(), Arc::new(hook)));
            Self(prefix.to_path_buf())
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = AFTER_SOURCE_OPEN_HOOKS.lock() {
                g.retain(|(p, _)| p != &self.0);
            }
        }
    }

    fn local_sink(src: &Path, dst: &Path) -> FsTransferSink {
        FsTransferSink::new(
            src.to_path_buf(),
            dst.to_path_buf(),
            FsSinkConfig {
                preserve_times: true,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        )
    }

    /// ssc-4 A12 (SOURCE_SIDE_CONTAINMENT D-C): the local copy reads the
    /// inode it opened and validated, never whatever the path names by
    /// the time the bytes are copied. A source atomically replaced
    /// between open and copy lands the OPENED file's bytes under the
    /// manifest header. (Pre-ssc-4 the cascade re-opened `src` by path
    /// inside `copy_file`, so the replacement's bytes landed under the
    /// old header.)
    #[tokio::test]
    async fn local_copy_lands_the_opened_inode_not_a_path_replacement() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let original: Vec<u8> = (0u8..=255).cycle().take(300_000).collect();
        let replacement: Vec<u8> = std::iter::repeat_n(0x5Au8, 300_000).collect();
        std::fs::write(src.join("a.bin"), &original).unwrap();
        std::fs::write(src.join("b.bin"), &replacement).unwrap();
        let src_for_hook = src.clone();
        let _hook = HookGuard::install(&src, move |opened| {
            if opened.ends_with("a.bin") {
                // Atomic replace of the path the copy opened.
                std::fs::rename(src_for_hook.join("b.bin"), src_for_hook.join("a.bin")).unwrap();
            }
        });

        let sink = local_sink(&src, &dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header(
                "a.bin",
                original.len() as u64,
            )))
            .await
            .unwrap();

        assert_eq!(outcome.files_failed_total, 0, "{:?}", outcome.failures);
        assert_eq!(outcome.files_written, 1);
        assert_eq!(
            std::fs::read(dst.join("a.bin")).unwrap(),
            original,
            "the OPENED inode's bytes land, not the replacement's"
        );
    }

    /// cr-ssc4-2: a source-side error after the copy started leaves NO
    /// destination file behind — not a truncated one a later size/mtime
    /// compare could mistake for a finished copy. The fault seam stands
    /// in for a mid-copy read error; the failure is this sink's, contained.
    #[tokio::test]
    async fn local_copy_error_after_the_write_started_leaves_no_partial_destination() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let bytes: Vec<u8> = (0u8..=255).cycle().take(200_000).collect();
        std::fs::write(src.join("a.bin"), &bytes).unwrap();
        // A stale prior copy at the destination: the in-place model
        // overwrites it; what must not survive is a partial.
        std::fs::write(dst.join("a.bin"), b"stale").unwrap();
        AFTER_COPY_FAULT_HOOKS.lock().unwrap().push((
            dst.clone(),
            Arc::new(|_: &Path| Err(std::io::Error::other("injected mid-copy source fault"))),
        ));
        let sink = local_sink(&src, &dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header(
                "a.bin",
                bytes.len() as u64,
            )))
            .await
            .unwrap();
        if let Ok(mut g) = AFTER_COPY_FAULT_HOOKS.lock() {
            g.retain(|(p, _)| p != &dst);
        }
        assert_eq!(outcome.files_failed_total, 1, "{:?}", outcome.failures);
        assert!(
            outcome.failures[0].reason.contains("source: read error"),
            "{:?}",
            outcome.failures
        );
        assert!(
            !dst.join("a.bin").exists(),
            "no partial destination file survives a contained source-side copy error"
        );
    }

    /// ssc-4 A12: a source that changed size after the copy opened it is
    /// not delivered under its manifest header — the post-copy re-stat of
    /// the SAME handle catches it, the partial is removed, the file is
    /// this sink's `source:` failure. (Pre-ssc-4 the current bytes landed
    /// under the manifest mtime.)
    #[tokio::test]
    async fn local_copy_reports_a_source_that_grew_after_open_and_removes_the_partial() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let original: Vec<u8> = (0u8..=255).cycle().take(200_000).collect();
        std::fs::write(src.join("wal.bin"), &original).unwrap();
        let _hook = HookGuard::install(&src, |opened| {
            if opened.ends_with("wal.bin") {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(opened)
                    .unwrap();
                f.write_all(&[0xAB; 1000]).unwrap();
            }
        });

        let sink = local_sink(&src, &dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header(
                "wal.bin",
                original.len() as u64,
            )))
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 0);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "wal.bin");
        assert!(
            outcome.failures[0].reason.starts_with(
                "source: changed size during transfer (manifest 200000 bytes, now 201000)"
            ),
            "{}",
            outcome.failures[0].reason
        );
        assert!(
            !dst.join("wal.bin").exists(),
            "a partial under a stale header never stays"
        );
    }

    /// ssc-4 A3 (local route): a source file the sink cannot open is that
    /// file's failure, reported with the `source:` prefix every other
    /// carrier uses.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_copy_reports_an_unopenable_source_with_the_source_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("locked.bin"), b"cannot be read").unwrap();
        std::fs::set_permissions(src.join("locked.bin"), std::fs::Permissions::from_mode(0o0))
            .unwrap();
        if std::fs::File::open(src.join("locked.bin")).is_ok() {
            eprintln!("running as a user that ignores mode 000; skipping");
            return;
        }

        let sink = local_sink(&src, &dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("locked.bin", 14)))
            .await
            .unwrap();

        assert_eq!(outcome.files_failed_total, 1);
        assert!(
            outcome.failures[0]
                .reason
                .starts_with("source: cannot open:"),
            "{}",
            outcome.failures[0].reason
        );
        assert!(!dst.join("locked.bin").exists());
    }

    /// otp-11a: a file-root File payload (empty relative_path — the
    /// enumeration root was a single file) writes dst_root itself;
    /// the joins would otherwise produce trailing-slash paths that
    /// fail ENOTDIR on a regular file. The local carrier is the only
    /// producer of this shape.
    #[test]
    fn file_root_payload_copies_root_to_root() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src.bin");
        let dst = tmp.path().join("dst.bin");
        std::fs::write(&src, b"root payload").unwrap();
        let header = make_file_header("", b"root payload".len() as u64);
        let outcome = write_file_payload(
            &src,
            None,
            &dst,
            None,
            None,
            &header,
            &FsSinkConfig::default(),
        )
        .unwrap();
        assert_eq!(outcome.files_written, 1);
        assert_eq!(std::fs::read(&dst).unwrap(), b"root payload");
    }

    #[test]
    fn source_mtime_keeps_subsecond_precision_over_wire_fallback() {
        let tmp = tempdir().unwrap();
        let source = tmp.path().join("source.bin");
        std::fs::write(&source, b"x").unwrap();
        let requested = crate::wire_metadata::system_time_of(1_700_000_000)
            + std::time::Duration::from_nanos(123_456_700);
        std::fs::set_times(&source, std::fs::FileTimes::new().set_modified(requested)).unwrap();
        let expected = std::fs::metadata(&source).unwrap().modified().unwrap();
        assert_ne!(
            expected
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
            0,
            "fixture lost sub-second mtime"
        );

        let actual = source_file_mtime(
            &source,
            Some(crate::wire_metadata::system_time_of(
                crate::wire_metadata::unix_seconds(expected),
            )),
        )
        .unwrap();

        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn fs_sink_copies_file() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let content = b"hello world";
        std::fs::write(src.join("file.txt"), content).unwrap();

        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("file.txt", content.len() as u64);
        let outcome = sink
            .write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, content.len() as u64);
        assert_eq!(std::fs::read(dst.join("file.txt")).unwrap(), content);
    }

    #[tokio::test]
    async fn fs_sink_dry_run_does_not_write() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        std::fs::write(src.join("file.txt"), b"data").unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: true,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("file.txt", 4);
        let outcome = sink
            .write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 0);
        assert!(!dst.join("file.txt").exists());
    }

    /// R58-F4 regression: dry-run for `write_payload` must NOT
    /// create destination subdirectories. Pre-fix `write_file_payload`
    /// mkdir'd `dst/sub/` for a header `sub/file.txt` before
    /// returning from the dry-run check.
    #[tokio::test]
    async fn fs_sink_dry_run_does_not_create_destination_dirs() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/file.txt"), b"data").unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: true,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("sub/file.txt", 4);
        let _ = sink
            .write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert!(
            !dst.join("sub").exists(),
            "dry-run must not create destination subdirectories \
             (R58-F4 — pre-fix mkdir ran before the dry-run check)"
        );
    }

    /// R58-F4 regression for the streaming receive path. `write_file_stream`
    /// is used by remote pull receive on the CLI side and by daemon push
    /// receive — the pre-fix create_dir_all ran above the dry-run
    /// short-circuit on both.
    #[tokio::test]
    async fn fs_sink_dry_run_write_file_stream_does_not_create_dirs() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: true,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("nested/dir/file.txt", 4);
        let mut reader: &[u8] = b"data";
        let outcome = sink.write_file_stream(&header, &mut reader).await.unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 0);
        assert!(
            !dst.join("nested").exists(),
            "dry-run streaming receive must not create destination dirs"
        );
    }

    /// sf-3b: all receive workers share one sink, so concurrent files in
    /// one directory should pay for parent readiness once per session.
    /// The counter is a portable proxy for the `mkdir` syscall measured by
    /// sf-3a; it keeps this regression guard independent of `strace`.
    #[tokio::test]
    async fn fs_sink_prepares_a_shared_parent_once() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = Arc::new(FsTransferSink::new(
            tmp.path().join("src"),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        ));

        let writes = (0..16).map(|index| {
            let sink = Arc::clone(&sink);
            async move {
                let header = make_file_header(&format!("shared/file-{index}.txt"), 1);
                let mut reader: &[u8] = b"x";
                sink.write_file_stream(&header, &mut reader).await.unwrap();
            }
        });
        futures::future::join_all(writes).await;

        assert_eq!(sink.parent_create_attempts(), 1);
        for index in 0..16 {
            assert_eq!(
                std::fs::read(dst.join(format!("shared/file-{index}.txt"))).unwrap(),
                b"x"
            );
        }
    }

    /// A successful readiness observation is only a cache, not authority
    /// over later filesystem state. If the directory disappears during a
    /// session, the missing-parent create failure evicts that generation
    /// and retries after recreating the parent.
    #[tokio::test]
    async fn fs_sink_recreates_a_cached_parent_after_removal() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().join("src"),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let first = make_file_header("shared/first.txt", 1);
        let mut first_reader: &[u8] = b"a";
        sink.write_file_stream(&first, &mut first_reader)
            .await
            .unwrap();
        std::fs::remove_dir_all(dst.join("shared")).unwrap();

        let second = make_file_header("shared/second.txt", 1);
        let mut second_reader: &[u8] = b"b";
        let outcome = sink
            .write_file_stream(&second, &mut second_reader)
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(sink.parent_create_attempts(), 2);
        assert_eq!(std::fs::read(dst.join("shared/second.txt")).unwrap(), b"b");
    }

    /// sf-3c: the streamed finalize path stamps mtime/permissions through
    /// the descriptor the file was just written with, instead of dropping
    /// it and reopening the destination by path
    /// (`docs/bench/sf3a-per-file-cost-2026-08-13/README.md` candidate 2 —
    /// one `openat`+`close` pair per file). `handle_metadata_stamps` is a
    /// portable proxy for that reopen, in the same style as sf-3b's
    /// `parent_create_attempts`: incremented immediately before each
    /// retained-handle stamp attempt, so this guard pins the call-site
    /// behavior without an OS-specific syscall tracer in CI. It also pins
    /// that the handle-based stamp still lands the wire mtime and
    /// permissions correctly.
    #[tokio::test]
    async fn fs_sink_stamps_streamed_metadata_without_reopening() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().join("src"),
            dst.clone(),
            FsSinkConfig {
                preserve_times: true,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let mtime_seconds = 1_700_000_000;
        for index in 0..8 {
            let mut header = make_file_header(&format!("file-{index}.txt"), 1);
            header.mtime_seconds = mtime_seconds;
            header.permissions = 0o640;
            let mut reader: &[u8] = b"x";
            sink.write_file_stream(&header, &mut reader).await.unwrap();
        }

        assert_eq!(
            sink.handle_metadata_stamps(),
            8,
            "every streamed file must stamp metadata through the retained \
             descriptor, not a by-path reopen"
        );
        for index in 0..8 {
            let path = dst.join(format!("file-{index}.txt"));
            let metadata = std::fs::metadata(&path).unwrap();
            let mtime = metadata.modified().unwrap();
            // Unix seconds, by the crate's own conversion: filetime's
            // `.seconds()` was 1601-epoch-based on Windows, and compared
            // to a unix wire value it failed by exactly 11644473600 there
            // while the stamped mtime was correct (CI runs
            // 31961332122/32084669325).
            assert_eq!(
                crate::wire_metadata::unix_seconds(mtime),
                mtime_seconds,
                "handle-based stamp must still set the wire mtime"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
            }
        }
    }

    /// sf-3d: every receive worker shares one sink, so siblings of one
    /// destination directory should pay for the containment
    /// canonicalization walk once per session. `containment_walks` is a
    /// portable proxy for the `readlink` storm sf-3a measured at 27–35
    /// calls/file (`docs/bench/sf3a-per-file-cost-2026-08-13/README.md`
    /// candidate 3), in the same style as sf-3b's `parent_create_attempts`.
    #[tokio::test]
    async fn fs_sink_canonicalizes_a_shared_parent_once() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("shared")).unwrap();
        let sink = Arc::new(FsTransferSink::new(
            tmp.path().join("src"),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        ));

        let writes = (0..16).map(|index| {
            let sink = Arc::clone(&sink);
            async move {
                let header = make_file_header(&format!("shared/file-{index}.txt"), 1);
                let mut reader: &[u8] = b"x";
                sink.write_file_stream(&header, &mut reader).await.unwrap();
            }
        });
        futures::future::join_all(writes).await;

        assert_eq!(
            sink.containment_walks(),
            1,
            "16 siblings must share one containment walk"
        );
        for index in 0..16 {
            assert_eq!(
                std::fs::read(dst.join(format!("shared/file-{index}.txt"))).unwrap(),
                b"x"
            );
        }
    }

    /// A cached verdict is a cache, not authority over later filesystem
    /// state. A parent that disappears and comes back is a different
    /// directory. Where nothing is held (sf-3d), the cached generation is
    /// evicted and the walk re-runs before the next file is admitted. Where
    /// the root is held (diff-resolve-uncached), no part below the root is
    /// believed from before at all: each is looked at again for each file,
    /// the one proof is the root's, and the file after it is judged by what
    /// stands now, with no walk again. Each in its mode — on Windows a sink
    /// holds nothing.
    #[tokio::test]
    async fn fs_sink_recanonicalizes_a_parent_recreated_mid_session() {
        let modes: &[bool] = if cfg!(unix) { &[true, false] } else { &[false] };
        for &held in modes {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(dst.join("shared")).unwrap();
            let sink = FsTransferSink::new(
                tmp.path().join("src"),
                dst.clone(),
                FsSinkConfig {
                    preserve_times: false,
                    dry_run: false,
                    checksum: None,
                    resume: false,
                    compare_mode: ComparisonMode::SizeMtime,
                    ignore_existing: false,
                    claims: None,
                },
            );
            #[cfg(unix)]
            let sink = if held { sink } else { sink.with_nothing_held() };
            assert_eq!(sink.containment.is_beneath_a_held_root(), held);

            let first = make_file_header("shared/first.txt", 1);
            let mut first_reader: &[u8] = b"a";
            sink.write_file_stream(&first, &mut first_reader)
                .await
                .unwrap();
            assert_eq!(sink.containment_walks(), 1);
            std::fs::remove_dir_all(dst.join("shared")).unwrap();

            let second = make_file_header("shared/second.txt", 1);
            let mut second_reader: &[u8] = b"b";
            sink.write_file_stream(&second, &mut second_reader)
                .await
                .unwrap();

            if held {
                assert_eq!(
                    sink.containment_walks(),
                    1,
                    "a vanished parent is looked at again, and is no part of the root's proof"
                );
            } else {
                assert_eq!(
                    sink.containment_walks(),
                    2,
                    "a vanished parent must be re-proved, not answered from cache"
                );
            }
            assert_eq!(std::fs::read(dst.join("shared/second.txt")).unwrap(), b"b");
        }
    }

    /// batch-member-walk-uncached: the members of a small-file batch — a tar
    /// shard's, and a file payload's — and the place each is written.
    #[cfg(unix)]
    fn batch_members() -> Vec<(String, Option<Vec<u8>>)> {
        let mut members: Vec<(String, Option<Vec<u8>>)> = [
            "top.txt",
            "ok/f",
            "fresh/deep/f",
            "wayout/f",
            "wayout/sub/f",
            "inlink/f",
            "dangle/f",
            "dangleout/f",
            "back/dst/ok/g",
            "back/outside/f",
            "blocker/f",
            "leafout",
            "loop1/f",
        ]
        .into_iter()
        .map(|name| (name.to_string(), None))
        .collect();
        if cfg!(target_os = "linux") {
            members.push(("raw\u{FFFD}/f".to_string(), Some(b"raw\xff/f".to_vec())));
            members.push((
                "raw\u{FFFD}/new/f".to_string(),
                Some(b"raw\xff/new/f".to_vec()),
            ));
        }
        members
    }

    /// The destination every case of the differential guard writes into, at
    /// `base/dst`, with `base/outside` beside it; and the source of each
    /// member, at `base/src`.
    #[cfg(unix)]
    fn batch_tree(base: &Path) {
        use std::os::unix::fs::symlink;
        let (dst, outside, src) = (base.join("dst"), base.join("outside"), base.join("src"));
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("victim"), b"v").unwrap();
        std::fs::create_dir_all(dst.join("ok")).unwrap();
        std::fs::write(dst.join("blocker"), b"a file").unwrap();
        symlink(outside.join("victim"), dst.join("leafout")).unwrap();
        symlink(&outside, dst.join("wayout")).unwrap();
        symlink(dst.join("nowhere"), dst.join("dangle")).unwrap();
        symlink(base.join("nowhere"), dst.join("dangleout")).unwrap();
        symlink("ok", dst.join("inlink")).unwrap();
        symlink(base, dst.join("back")).unwrap();
        symlink("loop2", dst.join("loop1")).unwrap();
        symlink("loop1", dst.join("loop2")).unwrap();
        if cfg!(target_os = "linux") {
            use std::os::unix::ffi::OsStrExt as _;
            std::fs::create_dir_all(dst.join(std::ffi::OsStr::from_bytes(b"raw\xff"))).unwrap();
        }
        for (name, raw) in batch_members() {
            use std::os::unix::ffi::OsStrExt as _;
            let rel = match &raw {
                Some(bytes) => PathBuf::from(std::ffi::OsStr::from_bytes(bytes)),
                None => PathBuf::from(&name),
            };
            let at = src.join(rel);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, name.as_bytes()).unwrap();
        }
    }

    /// What a batch writer did: each member's failure, by name, its words
    /// with the case's own directory taken out; how many it wrote; and every
    /// name now outside the destination.
    #[cfg(unix)]
    fn batch_said(
        base: &Path,
        outcome: &SinkOutcome,
    ) -> (Vec<(String, String)>, usize, Vec<String>) {
        let shown = base.display().to_string();
        let mut failed: Vec<(String, String)> = outcome
            .failures
            .iter()
            .map(|failure| {
                (
                    failure.relative_path.clone(),
                    failure.reason.replace(&shown, "<base>"),
                )
            })
            .collect();
        failed.sort();
        let mut outside: Vec<String> = Vec::new();
        let mut walk = vec![base.join("outside")];
        while let Some(at) = walk.pop() {
            for entry in std::fs::read_dir(&at).unwrap().flatten() {
                outside.push(entry.path().display().to_string().replace(&shown, "<base>"));
                if entry.file_type().unwrap().is_dir() {
                    walk.push(entry.path());
                }
            }
        }
        outside.sort();
        (failed, outcome.files_written, outside)
    }

    /// batch-member-walk-uncached, the differential guard at the batch
    /// writers: a tar shard's members, and file payloads, written through
    /// the sink's cache — the root held, and nothing held — fail and land
    /// exactly as they do walking each place alone, over every case the
    /// cache's own differential guard has: the same members refused, by the
    /// same words, the same written, and nothing outside either way.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_batch_writers_cached_verdicts_are_their_uncached_ones() {
        let members = batch_members();
        let headers: Vec<FileHeader> = members
            .iter()
            .map(|(name, raw)| FileHeader {
                raw_relative_path: raw.clone(),
                ..make_file_header(name, name.len() as u64)
            })
            .collect();
        let mut builder = tar::Builder::new(Vec::new());
        for (name, _) in &members {
            let mut header = tar::Header::new_gnu();
            header.set_size(name.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, name.as_bytes())
                .unwrap();
        }
        let tar_data = builder.into_inner().unwrap();
        let config = FsSinkConfig::default();
        for held in [true, false] {
            for shard in [true, false] {
                let mut said = Vec::new();
                for cached in [false, true] {
                    let tmp = tempdir().unwrap();
                    let base = std::fs::canonicalize(tmp.path()).unwrap();
                    batch_tree(&base);
                    let dst = base.join("dst");
                    let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
                    let within = if held {
                        crate::copy::Within::hold(canonical)
                    } else {
                        crate::copy::Within::unheld(canonical)
                    };
                    assert_eq!(within.holds_a_directory(), held);
                    let cache = containment_for(Some(&within));
                    let containment = cached.then_some(&cache);
                    let outcome = if shard {
                        write_tar_shard_payload(
                            &base.join("src"),
                            &dst,
                            Some(&within),
                            containment,
                            &headers,
                            &tar_data,
                            &config,
                            None,
                        )
                        .unwrap()
                    } else {
                        let mut outcome = SinkOutcome::default();
                        for header in &headers {
                            outcome.merge(
                                &write_file_payload(
                                    &base.join("src"),
                                    None,
                                    &dst,
                                    Some(&within),
                                    containment,
                                    header,
                                    &config,
                                )
                                .unwrap(),
                            );
                        }
                        outcome
                    };
                    if cached {
                        assert!(
                            cache.walks() > 0,
                            "held {held}, shard {shard}: the cache was asked"
                        );
                    }
                    said.push(batch_said(&base, &outcome));
                }
                assert!(
                    !said[0].0.is_empty(),
                    "held {held}, shard {shard}: the cases refuse members"
                );
                assert_eq!(
                    said[0].2,
                    ["<base>/outside/sub", "<base>/outside/victim"],
                    "held {held}, shard {shard}: nothing outside"
                );
                assert_eq!(
                    said[1], said[0],
                    "held {held}, shard {shard}: cached against walked alone"
                );
            }
        }
    }

    /// batch-member-walk-uncached: a member whose place a link out came to
    /// after its parent was proven — a first write through the cache, then
    /// the directory exchanged before the next member's check — fails alone,
    /// nothing written outside, and the rest of its batch lands: a tar
    /// shard's member and a file payload alike, the root held and nothing
    /// held (as on Windows, where the check is the only line).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_batch_member_whose_place_a_link_came_to_after_its_proof_fails_alone() {
        for held in [true, false] {
            for shard in [true, false] {
                let case = format!("held {held}, shard {shard}");
                let tmp = tempdir().unwrap();
                let base = std::fs::canonicalize(tmp.path()).unwrap();
                let (dst, outside, src) =
                    (base.join("dst"), base.join("outside"), base.join("src"));
                std::fs::create_dir_all(dst.join("a")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                for name in ["a/first", "a/x", "other/y"] {
                    std::fs::create_dir_all(src.join(name).parent().unwrap()).unwrap();
                    std::fs::write(src.join(name), name.as_bytes()).unwrap();
                }
                let sink = FsTransferSink::new(src.clone(), dst.clone(), FsSinkConfig::default());
                let sink = if held { sink } else { sink.with_nothing_held() };
                assert_eq!(sink.containment.is_beneath_a_held_root(), held, "{case}");
                // The proof: a first member of `a/`, written.
                let first = sink
                    .write_payload(PreparedPayload::File(make_file_header("a/first", 7)))
                    .await
                    .unwrap();
                assert_eq!(first.files_written, 1, "{case}: {first:?}");
                let walks = sink.containment_walks();
                let _seam = a_link_put_in_place_before_the_writer_checks(&dst, "a", &outside);
                let names = ["a/x", "other/y"];
                let headers: Vec<FileHeader> = names
                    .iter()
                    .map(|name| make_file_header(name, name.len() as u64))
                    .collect();
                let outcome = if shard {
                    let mut builder = tar::Builder::new(Vec::new());
                    for name in names {
                        let mut header = tar::Header::new_gnu();
                        header.set_size(name.len() as u64);
                        header.set_mode(0o644);
                        header.set_cksum();
                        builder
                            .append_data(&mut header, name, name.as_bytes())
                            .unwrap();
                    }
                    sink.write_payload(PreparedPayload::TarShard {
                        headers,
                        data: builder.into_inner().unwrap(),
                        skipped: Vec::new(),
                    })
                    .await
                    .unwrap()
                } else {
                    let mut outcome = SinkOutcome::default();
                    for header in headers {
                        outcome.merge(
                            &sink
                                .write_payload(PreparedPayload::File(header))
                                .await
                                .unwrap(),
                        );
                    }
                    outcome
                };
                assert!(
                    sink.containment_walks() > walks,
                    "{case}: the changed way walked again"
                );
                assert_eq!(
                    std::fs::read_dir(&outside).unwrap().count(),
                    0,
                    "{case}: nothing outside"
                );
                assert_eq!(outcome.failures.len(), 1, "{case}: {outcome:?}");
                assert_eq!(outcome.failures[0].relative_path, "a/x", "{case}");
                assert_eq!(
                    std::fs::read(dst.join("other/y")).unwrap(),
                    b"other/y",
                    "{case}"
                );
            }
        }
    }

    /// batch-member-walk-uncached (mend 1), at each batch writer: the root
    /// proven by a first member directly in it, then the destination root's
    /// path given to another directory — its ancestor exchanged for a link
    /// to an empty one elsewhere — and a member whose first directory is not
    /// there. Nothing held (Windows, every write by its path): refused, by its
    /// own walk, and nothing written elsewhere. The root held: believed, and
    /// made beneath the hold, in the directory held — a file payload lands
    /// there; a tar member's completion, looking by the destination's path,
    /// finds another file and removes its copy. Nothing elsewhere either way.
    #[cfg(unix)]
    #[test]
    fn a_batch_member_below_a_part_not_there_sees_the_roots_path_given_away() {
        for held in [false, true] {
            for shard in [true, false] {
                let case = format!("held {held}, shard {shard}");
                let tmp = tempdir().unwrap();
                let base = std::fs::canonicalize(tmp.path()).unwrap();
                let (dst, elsewhere, src) = (
                    base.join("area").join("dst"),
                    base.join("elsewhere").join("dst"),
                    base.join("src"),
                );
                std::fs::create_dir_all(&dst).unwrap();
                std::fs::create_dir_all(&elsewhere).unwrap();
                for name in ["first.txt", "a/b/f"] {
                    std::fs::create_dir_all(src.join(name).parent().unwrap()).unwrap();
                    std::fs::write(src.join(name), name.as_bytes()).unwrap();
                }
                let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
                let within = if held {
                    crate::copy::Within::hold(canonical)
                } else {
                    crate::copy::Within::unheld(canonical)
                };
                let cache = containment_for(Some(&within));
                assert_eq!(cache.is_beneath_a_held_root(), held, "{case}");
                let config = FsSinkConfig::default();
                let write = |name: &str| -> SinkOutcome {
                    let header = make_file_header(name, name.len() as u64);
                    if shard {
                        let mut builder = tar::Builder::new(Vec::new());
                        let mut tar_header = tar::Header::new_gnu();
                        tar_header.set_size(name.len() as u64);
                        tar_header.set_mode(0o644);
                        tar_header.set_cksum();
                        builder
                            .append_data(&mut tar_header, name, name.as_bytes())
                            .unwrap();
                        write_tar_shard_payload(
                            &src,
                            &dst,
                            Some(&within),
                            Some(&cache),
                            &[header],
                            &builder.into_inner().unwrap(),
                            &config,
                            None,
                        )
                        .unwrap()
                    } else {
                        write_file_payload(
                            &src,
                            None,
                            &dst,
                            Some(&within),
                            Some(&cache),
                            &header,
                            &config,
                        )
                        .unwrap()
                    }
                };
                let first = write("first.txt");
                assert_eq!(first.files_written, 1, "{case}: {first:?}");
                std::fs::rename(base.join("area"), base.join("area.old")).unwrap();
                std::os::unix::fs::symlink(base.join("elsewhere"), base.join("area")).unwrap();
                let outcome = write("a/b/f");
                assert_eq!(
                    std::fs::read_dir(&elsewhere).unwrap().count(),
                    0,
                    "{case}: nothing written elsewhere"
                );
                if held && !shard {
                    // A file payload: written beneath the hold, in the
                    // directory held.
                    assert_eq!(outcome.files_written, 1, "{case}: {outcome:?}");
                    assert_eq!(
                        std::fs::read(base.join("area.old/dst/a/b/f")).unwrap(),
                        b"a/b/f",
                        "{case}: written in the directory held"
                    );
                } else if held {
                    // A tar member: made beneath the hold, in the directory
                    // held — where its completion, which looks at the file by
                    // the destination's path, finds another there, removes its
                    // copy and fails the member alone.
                    assert_eq!(outcome.files_written, 0, "{case}: {outcome:?}");
                    assert!(
                        outcome
                            .removed_incomplete()
                            .contains(&EntryName::of("a/b/f", None)),
                        "{case}: {outcome:?}"
                    );
                    assert!(
                        base.join("area.old/dst/a/b").is_dir(),
                        "{case}: its directories made in the directory held"
                    );
                    assert_eq!(
                        std::fs::read_dir(base.join("area.old/dst/a/b"))
                            .unwrap()
                            .count(),
                        0,
                        "{case}: and its copy not left there"
                    );
                } else {
                    assert_eq!(outcome.files_written, 0, "{case}: {outcome:?}");
                    assert_eq!(outcome.failures.len(), 1, "{case}: {outcome:?}");
                    assert!(
                        outcome.failures[0]
                            .reason
                            .contains("at the destination is a link that leads outside"),
                        "{case}: {}",
                        outcome.failures[0].reason
                    );
                }
            }
        }
    }

    /// diff-resolve-uncached, what each mode believes, at the writer: the
    /// destination root's path given to another directory — its ancestor
    /// exchanged for a link out — after a first write, then a write into a
    /// parent not proven yet. Nothing held (as on Windows), the parent's walk
    /// refuses it, alone, before anything is written. The root held, the
    /// root's proof answers, and the write is made beneath the hold, in the
    /// directory held — where its completion, which looks at the file by the
    /// destination's path, finds another there, removes its copy and fails
    /// the entry alone. Either way nothing is written outside, nor left —
    /// each way a destination reaches a place.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_writes_into_the_root_it_holds_when_the_roots_path_is_given_away() {
        for &(way, off) in crate::copy::EACH_WAY {
            for held in [true, false] {
                let case = format!("{way}, held {held}");
                let tmp = tempdir().unwrap();
                let base = std::fs::canonicalize(tmp.path()).unwrap();
                let _switched = crate::copy::kernel_walk_switched(&base, off);
                let dst = base.join("area").join("dst");
                for dir in ["sub", "newdir"] {
                    std::fs::create_dir_all(dst.join(dir)).unwrap();
                    std::fs::create_dir_all(base.join("outside/dst").join(dir)).unwrap();
                }
                let sink =
                    FsTransferSink::new(base.join("src"), dst.clone(), FsSinkConfig::default());
                let sink = if held { sink } else { sink.with_nothing_held() };
                assert_eq!(sink.containment.is_beneath_a_held_root(), held, "{case}");
                let first = make_file_header("sub/first.txt", 1);
                let mut first_reader: &[u8] = b"a";
                sink.write_file_stream(&first, &mut first_reader)
                    .await
                    .unwrap();
                std::fs::rename(base.join("area"), base.join("area.old")).unwrap();
                std::os::unix::fs::symlink(base.join("outside"), base.join("area")).unwrap();

                let second = make_file_header("newdir/second.txt", 1);
                let mut second_reader: &[u8] = b"b";
                let outcome = sink
                    .write_file_stream(&second, &mut second_reader)
                    .await
                    .unwrap_or_else(|e| panic!("{case}: one entry's, not the session's: {e:#}"));
                assert_eq!(
                    std::fs::read_dir(base.join("outside/dst/newdir"))
                        .unwrap()
                        .count(),
                    0,
                    "{case}: nothing written outside"
                );
                if held {
                    assert_eq!(outcome.files_written, 0, "{case}: {outcome:?}");
                    assert_eq!(outcome.failures.len(), 1, "{case}: {outcome:?}");
                    assert_eq!(outcome.failures[0].relative_path, "newdir/second.txt");
                    assert!(
                        outcome
                            .removed_incomplete()
                            .contains(&EntryName::of("newdir/second.txt", None)),
                        "{case}: its copy, made in the directory held, removed: {outcome:?}"
                    );
                    assert_eq!(
                        std::fs::read_dir(base.join("area.old/dst/newdir"))
                            .unwrap()
                            .count(),
                        0,
                        "{case}: nothing left in the directory held"
                    );
                } else {
                    assert_refused_alone(&outcome, "newdir/second.txt");
                }
            }
        }
    }

    /// TREE_FIDELITY D5 (slice 3): a directory the source carries is made
    /// as a parent is made — beneath the root the sink holds, by the
    /// directory that holds it, never by its path looked up again. A
    /// directory on its way exchanged for a link out of the destination
    /// after its place was resolved, and before it is made: nothing is made
    /// outside, the directory fails as itself — said as a directory's — and
    /// the others are made. Each way the destination is walked (the kernel's
    /// own walk beneath the root, and one name at a time).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_carried_directory_is_made_beneath_the_root_held_never_through_a_link() {
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let _switched = crate::copy::kernel_walk_switched(&root, off);
            let (dst, outside) = (root.join("dst"), root.join("outside"));
            std::fs::create_dir_all(dst.join("d")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let sink = FsTransferSink::new(PathBuf::new(), dst.clone(), FsSinkConfig::default());
            let _seam =
                crate::copy::exchange_for_a_link_before_the_write_opens(&dst, "d", &outside);
            let outcome = sink
                .make_directories(vec![
                    crate::entry_kind::directory_header("d/e".into(), None),
                    crate::entry_kind::directory_header("fine/deeper".into(), None),
                ])
                .await
                .unwrap();
            assert!(
                !outside.join("e").exists(),
                "{way}: nothing is made outside"
            );
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{way}: nothing at all outside"
            );
            assert!(dst.join("fine/deeper").is_dir(), "{way}: the rest is made");
            assert_eq!(outcome.files_failed_total, 1, "{way}: {outcome:?}");
            assert_eq!(outcome.failures[0].relative_path, "d/e", "{way}");
            assert_eq!(
                outcome.failures[0].entry_kind,
                crate::generated::ManifestEntryKind::Directory,
                "{way}: said as a directory"
            );
            // Made beneath the root: counted, the two of `fine/deeper`.
            assert_eq!(sink.directories_made(), 2, "{way}");
        }
    }

    /// TREE_FIDELITY D9 (slice 3): every directory a sink makes is counted
    /// once — a parent made for a file too — and one already there is not.
    #[tokio::test]
    async fn a_sink_counts_every_directory_it_makes_once() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("there")).unwrap();
        let sink = FsTransferSink::new(PathBuf::new(), dst.clone(), FsSinkConfig::default());
        let header = make_file_header("p/q/f.txt", 1);
        let mut body: &[u8] = b"f";
        sink.write_file_stream(&header, &mut body).await.unwrap();
        assert_eq!(sink.directories_made(), 2, "p and p/q, made for the file");
        let outcome = sink
            .make_directories(vec![
                crate::entry_kind::directory_header("p/q".into(), None),
                crate::entry_kind::directory_header("p".into(), None),
                crate::entry_kind::directory_header("there".into(), None),
                crate::entry_kind::directory_header("new".into(), None),
            ])
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(sink.directories_made(), 3, "and `new` alone besides");
        // A sink that writes nothing makes none.
        let dry = FsTransferSink::new(
            PathBuf::new(),
            tmp.path().join("dry"),
            FsSinkConfig {
                dry_run: true,
                ..FsSinkConfig::default()
            },
        );
        dry.make_directories(vec![crate::entry_kind::directory_header("x".into(), None)])
            .await
            .unwrap();
        assert!(!tmp.path().join("dry").exists());
        assert_eq!(dry.directories_made(), 0);
    }

    /// TREE_FIDELITY slice 2: `outcome` is one entry, `relative_path`,
    /// refused for a link at the destination that leads outside — failed
    /// by itself, nothing written, as the comparison refuses it.
    #[cfg(unix)]
    fn assert_refused_alone(outcome: &SinkOutcome, relative_path: &str) {
        assert_eq!(outcome.files_written, 0, "{outcome:?}");
        assert_eq!(outcome.failures.len(), 1, "{outcome:?}");
        assert_eq!(outcome.failures[0].relative_path, relative_path);
        assert!(
            outcome.failures[0]
                .reason
                .contains("at the destination is a link that leads outside the destination"),
            "{}",
            outcome.failures[0].reason
        );
    }

    /// sf-3d adversarial guard: the escape a cache could plausibly admit.
    /// A parent proved contained early in the session is swapped for a
    /// symlink pointing outside the destination root, then a sibling file
    /// arrives for it. The cached verdict must not answer — the swap
    /// changes the chain's no-follow shape, so the full walk runs and
    /// refuses exactly as it did before the cache existed.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_refuses_a_parent_swapped_for_an_escape_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("shared")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        let first = make_file_header("shared/first.txt", 1);
        let mut first_reader: &[u8] = b"a";
        sink.write_file_stream(&first, &mut first_reader)
            .await
            .unwrap();

        std::fs::remove_dir_all(dst.join("shared")).unwrap();
        symlink(&outside, dst.join("shared")).unwrap();

        let escaped = make_file_header("shared/escaped.txt", 1);
        let mut escaped_reader: &[u8] = b"b";
        // TREE_FIDELITY slice 2: refused as that entry, alone.
        let outcome = sink
            .write_file_stream(&escaped, &mut escaped_reader)
            .await
            .expect("a parent swapped for an escape symlink fails its entry, not the session");
        assert_refused_alone(&outcome, "shared/escaped.txt");
        assert!(
            !outside.join("escaped.txt").exists(),
            "the refusal must happen before any write leaves the destination root"
        );
    }

    /// The other half of the same guard: the parent is untouched and its
    /// verdict is legitimately cached, but the DESTINATION ITSELF already
    /// exists as a symlink pointing outside. A parent verdict must never
    /// answer for a symlink leaf.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_refuses_an_escaping_symlink_leaf_under_a_cached_parent() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("shared")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"sensitive").unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        let first = make_file_header("shared/first.txt", 1);
        let mut first_reader: &[u8] = b"a";
        sink.write_file_stream(&first, &mut first_reader)
            .await
            .unwrap();

        symlink(outside.join("victim.txt"), dst.join("shared/victim.txt")).unwrap();

        let escaped = make_file_header("shared/victim.txt", 9);
        let mut escaped_reader: &[u8] = b"overwrite";
        // TREE_FIDELITY slice 2: refused as that entry, alone.
        let outcome = sink
            .write_file_stream(&escaped, &mut escaped_reader)
            .await
            .expect("an escaping symlink leaf fails its entry, not the session");
        assert_refused_alone(&outcome, "shared/victim.txt");
        assert_eq!(
            std::fs::read(outside.join("victim.txt")).unwrap(),
            b"sensitive"
        );
    }

    /// sf-3d second cut: the resume-completion path stamps mtime and
    /// permissions through the descriptor its truncation already holds,
    /// instead of dropping it and re-addressing the destination by path —
    /// the sf-3c treatment applied to the path sf-3c left out of scope.
    /// `resumed_handle_metadata_stamps` is the same style of portable
    /// proxy as sf-3c's `handle_metadata_stamps`: incremented immediately
    /// before each retained-handle stamp attempt.
    #[tokio::test]
    async fn fs_sink_stamps_resumed_metadata_without_reopening() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        let mtime_seconds = 1_700_000_000;
        for index in 0..4 {
            let relative_path = format!("resumed-{index}.bin");
            sink.write_payload(PreparedPayload::FileBlock {
                name: crate::entry_name::EntryName::from(relative_path.clone()),
                offset: 0,
                bytes: vec![0xABu8; 32],
            })
            .await
            .unwrap();
            let outcome = sink
                .write_payload(PreparedPayload::FileBlockComplete {
                    name: relative_path.into(),
                    total_size: 32,
                    mtime_seconds,
                    permissions: 0o640,
                    windows_metadata: None,
                })
                .await
                .unwrap();
            assert_eq!(outcome.files_written, 1);
        }

        assert_eq!(
            sink.resumed_handle_metadata_stamps(),
            4,
            "every resume completion must stamp metadata through the \
             truncation descriptor, not a by-path reopen"
        );
        for index in 0..4 {
            let path = dst.join(format!("resumed-{index}.bin"));
            let metadata = std::fs::metadata(&path).unwrap();
            // Unix seconds, by the crate's own conversion: filetime's
            // `.seconds()` was 1601-epoch-based on Windows, and compared
            // to a unix wire value it failed there by exactly 11644473600
            // while the stamped mtime was correct.
            assert_eq!(
                crate::wire_metadata::unix_seconds(metadata.modified().unwrap()),
                mtime_seconds,
                "handle-based stamp must still set the wire mtime"
            );
            assert_eq!(metadata.len(), 32);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
            }
        }
    }

    #[tokio::test]
    async fn fs_sink_skips_unchanged_file() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let content = b"identical content";
        std::fs::write(src.join("same.txt"), content).unwrap();
        std::fs::write(dst.join("same.txt"), content).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst,
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("same.txt", content.len() as u64);
        let outcome = sink
            .write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 0); // skipped — no copy needed
    }

    #[tokio::test]
    async fn fs_sink_extracts_tar_shard() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        // Build a tar archive in memory
        let mut builder = tar::Builder::new(Vec::new());
        let content_a = b"file a content";
        let content_b = b"file b content";

        let mut header_a = tar::Header::new_gnu();
        header_a.set_size(content_a.len() as u64);
        header_a.set_mode(0o644);
        header_a.set_cksum();
        builder
            .append_data(&mut header_a, "a.txt", &content_a[..])
            .unwrap();

        let mut header_b = tar::Header::new_gnu();
        header_b.set_size(content_b.len() as u64);
        header_b.set_mode(0o644);
        header_b.set_cksum();
        builder
            .append_data(&mut header_b, "sub/b.txt", &content_b[..])
            .unwrap();

        let tar_data = builder.into_inner().unwrap();

        let headers = vec![
            make_file_header("a.txt", content_a.len() as u64),
            make_file_header("sub/b.txt", content_b.len() as u64),
        ];

        // Use a dummy src_root (not used for tar shards)
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data: tar_data,
                skipped: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 2);
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), content_a);
        assert_eq!(std::fs::read(dst.join("sub/b.txt")).unwrap(), content_b);
    }

    #[tokio::test]
    async fn local_tar_shard_preserves_source_subsecond_mtime() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let content = b"timestamped tar member";
        let source = src.join("member.bin");
        std::fs::write(&source, content).unwrap();
        std::fs::set_times(
            &source,
            std::fs::FileTimes::new().set_modified(
                crate::wire_metadata::system_time_of(1_700_000_000)
                    + std::time::Duration::from_nanos(123_456_700),
            ),
        )
        .unwrap();
        let source_time = std::fs::metadata(&source).unwrap().modified().unwrap();
        assert_ne!(
            source_time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
            0,
            "fixture lost sub-second mtime"
        );

        let mut builder = tar::Builder::new(Vec::new());
        let mut tar_header = tar::Header::new_gnu();
        tar_header.set_size(content.len() as u64);
        tar_header.set_mode(0o644);
        tar_header.set_cksum();
        builder
            .append_data(&mut tar_header, "member.bin", &content[..])
            .unwrap();
        let data = builder.into_inner().unwrap();

        let mut file_header = make_file_header("member.bin", content.len() as u64);
        file_header.mtime_seconds = crate::wire_metadata::unix_seconds(source_time);
        let sink = FsTransferSink::new(src, dst.clone(), FsSinkConfig::default());
        sink.write_payload(PreparedPayload::TarShard {
            headers: vec![file_header],
            data,
            skipped: Vec::new(),
        })
        .await
        .unwrap();

        let destination_time = std::fs::metadata(dst.join("member.bin"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(destination_time, source_time);
    }

    #[tokio::test]
    async fn fs_sink_creates_nested_directories() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(src.join("a/b/c")).unwrap();

        let content = b"deep file";
        std::fs::write(src.join("a/b/c/deep.txt"), content).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("a/b/c/deep.txt", content.len() as u64);
        sink.write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert_eq!(std::fs::read(dst.join("a/b/c/deep.txt")).unwrap(), content);
    }

    #[tokio::test]
    async fn null_sink_counts_file() {
        let sink = NullSink::new();
        let header = make_file_header("test.bin", 1024);
        let outcome = sink
            .write_payload(PreparedPayload::File(header))
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 1024);
    }

    #[tokio::test]
    async fn null_sink_counts_tar_shard() {
        let sink = NullSink::new();
        let headers = vec![
            make_file_header("a.txt", 100),
            make_file_header("b.txt", 200),
            make_file_header("c.txt", 300),
        ];
        let data = vec![0u8; 4096]; // fake tar data

        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data,
                skipped: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 3);
        assert_eq!(outcome.bytes_written, 4096);
    }

    #[tokio::test]
    async fn null_sink_root_is_dev_null() {
        let sink = NullSink::new();
        assert_eq!(sink.root(), Path::new("/dev/null"));
    }

    // ─── Path-safety end-to-end (F1) ──────────────────────────────────
    //
    // The shared `path_safety` module has its own unit tests covering the
    // validator's surface. These tests exercise the FsTransferSink end of
    // the chain to confirm a malicious wire path is rejected before any
    // filesystem write happens. They protect against future regressions
    // where a sink-level call site bypasses `safe_join`.

    async fn assert_sink_rejects(rel: &str) {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );
        let header = make_file_header(rel, 4);
        // Use write_file_stream so we exercise the sink.rs:218 site that
        // F1 hardens. An empty reader is fine — validation happens before
        // any byte is consumed.
        let mut empty: &[u8] = b"";
        let result = sink.write_file_stream(&header, &mut empty).await;
        assert!(
            result.is_err(),
            "expected rejection for malicious wire path {:?}, but got Ok",
            rel
        );
        // Sibling-of-dst guard: nothing was written to a sibling
        // directory under tmp.
        let sibling_attack = tmp.path().join("evil");
        assert!(
            !sibling_attack.exists(),
            "malicious path {:?} caused write outside dst_root",
            rel
        );
    }

    #[tokio::test]
    async fn fs_sink_rejects_parent_dir_traversal() {
        assert_sink_rejects("../evil").await;
    }

    #[tokio::test]
    async fn fs_sink_rejects_nested_parent_dir() {
        assert_sink_rejects("subdir/../../../evil").await;
    }

    #[tokio::test]
    async fn fs_sink_rejects_unix_absolute() {
        assert_sink_rejects("/tmp/evil").await;
    }

    #[tokio::test]
    async fn fs_sink_rejects_windows_drive() {
        assert_sink_rejects("C:\\evil").await;
    }

    #[tokio::test]
    async fn fs_sink_rejects_unc() {
        assert_sink_rejects("\\\\server\\share\\evil").await;
    }

    #[tokio::test]
    async fn fs_sink_rejects_nul_byte() {
        assert_sink_rejects("foo\0bar").await;
    }

    #[tokio::test]
    async fn fs_sink_accepts_filename_containing_dot_dot() {
        // `foo..bar` is a valid filename — only `..` as a *component* is
        // dangerous. Confirms the new validator is precise enough to not
        // reject legitimate names (the previous `rel.contains("..")`
        // check was too aggressive here).
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let content = b"valid";
        let header = make_file_header("foo..bar.txt", content.len() as u64);
        let mut reader: &[u8] = content;
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("filename containing literal `..` must be accepted");

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, content.len() as u64);
        assert_eq!(std::fs::read(dst.join("foo..bar.txt")).unwrap(), content);
    }

    #[tokio::test]
    async fn fs_sink_accepts_empty_path_for_single_file_dest() {
        // Single-file destination case: dst_root is itself the final
        // file path, header.relative_path == "" by convention. This
        // path must remain working even with the safe_join chokepoint.
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        // dst_root is the file path itself, not a directory.
        let dst_root = tmp.path().join("output.bin");

        let sink = FsTransferSink::new(
            src,
            dst_root.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let content = b"single-file content";
        let header = make_file_header("", content.len() as u64);
        let mut reader: &[u8] = content;
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("empty relative_path must use dst_root verbatim");

        assert_eq!(outcome.bytes_written, content.len() as u64);
        assert_eq!(std::fs::read(&dst_root).unwrap(), content);
    }

    /// R46-F3 regression: a destination root containing a pre-
    /// existing escape symlink must reject any peer-controlled
    /// wire path that would write through it. Pre-fix the sink ran
    /// only `safe_join` (lexical), which accepts `link/file.txt`
    /// because lexically that's just two components — the symlink
    /// resolution happens at write time and would land outside the
    /// destination root. unix-only because the test relies on
    /// `std::os::unix::fs::symlink`.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_rejects_write_through_pre_existing_escape_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Pre-existing escape symlink inside dst.
        symlink(&outside, dst.join("link")).unwrap();

        let sink = FsTransferSink::new(
            src,
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        // Wire path joining through `link` resolves to /outside/victim.txt.
        let content = b"would-be exfiltration";
        let header = make_file_header("link/victim.txt", content.len() as u64);
        let mut reader: &[u8] = content;
        // TREE_FIDELITY slice 2: rejected as that entry, alone.
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("R46-F3: a write through an escape symlink fails its entry");
        assert_refused_alone(&outcome, "link/victim.txt");
        assert!(
            !outside.join("victim.txt").exists(),
            "victim file should NOT have been written outside dst"
        );
    }

    /// R47-F1 regression: the `write_payload` arm for
    /// `PreparedPayload::File` must reject a wire-controlled path
    /// that would write through a pre-existing dst escape symlink.
    /// Pre-fix `write_file_payload` lexically joined dst_root +
    /// header.relative_path, so `dst/link → /outside` plus a
    /// payload header for `link/victim` would land outside dst.
    /// The daemon's push-receive path flows through this same
    /// helper via `execute_receive_pipeline`, so this also closes
    /// the daemon-side push escape vector.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_write_payload_file_rejects_escape() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // Source file the planner would have prepared.
        std::fs::write(src_root.join("link/victim.txt"), b"payload").ok();
        std::fs::create_dir_all(src_root.join("link")).unwrap();
        std::fs::write(src_root.join("link/victim.txt"), b"payload").unwrap();

        // Pre-existing escape symlink in the destination.
        symlink(&outside, dst.join("link")).unwrap();

        let sink = FsTransferSink::new(
            src_root.clone(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let header = make_file_header("link/victim.txt", 7);
        let payload = PreparedPayload::File(header);
        // TREE_FIDELITY slice 2: rejected as that entry, alone.
        let outcome = sink
            .write_payload(payload)
            .await
            .expect("R47-F1: PreparedPayload::File through an escape symlink fails its entry");
        assert_refused_alone(&outcome, "link/victim.txt");
        assert!(
            !outside.join("victim.txt").exists(),
            "file payload must not write outside dst"
        );
    }

    /// R47-F1 regression: the `write_payload` arm for
    /// `PreparedPayload::TarShard` must reject any extracted entry
    /// whose destination path resolves outside dst via a pre-
    /// existing dst escape symlink. Pre-fix `write_tar_shard_payload`
    /// used `safe_extract_tar_shard` which does lexical
    /// validation but not canonical containment, so a tar with
    /// entry path `link/victim` plus `dst/link → /outside` would
    /// land bytes in /outside/victim.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_sink_write_payload_tar_shard_rejects_escape() {
        use std::os::unix::fs::symlink;
        use tar::{Builder, EntryType, Header as TarHeader};

        let tmp = tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Pre-existing escape symlink in destination.
        symlink(&outside, dst.join("link")).unwrap();

        // Build a tar with a single entry pointing through `link/`.
        let content = b"tar-shard payload";
        let mut tar_buf: Vec<u8> = Vec::new();
        {
            let mut builder = Builder::new(&mut tar_buf);
            let mut hdr = TarHeader::new_gnu();
            hdr.set_entry_type(EntryType::Regular);
            hdr.set_size(content.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_path("link/victim.txt").unwrap();
            hdr.set_cksum();
            builder.append(&hdr, &content[..]).unwrap();
            builder.finish().unwrap();
        }

        let headers = vec![make_file_header("link/victim.txt", content.len() as u64)];

        let sink = FsTransferSink::new(
            src_root.clone(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        );

        let payload = PreparedPayload::TarShard {
            headers,
            data: tar_buf,
            skipped: Vec::new(),
        };
        // TREE_FIDELITY slice 2: rejected as that member, alone.
        let outcome = sink
            .write_payload(payload)
            .await
            .expect("R47-F1: a tar shard entry through an escape symlink fails as that member");
        assert_refused_alone(&outcome, "link/victim.txt");
        assert!(
            !outside.join("victim.txt").exists(),
            "tar shard must not write outside dst"
        );
    }

    /// c-1b round 2 regression: tar shards land via `write_payload`,
    /// not `write_file_stream`, so the chunk-granular byte hook
    /// inside `receive_stream_double_buffered` never fires for them.
    /// `write_payload` now reports `outcome.bytes_written` against
    /// the sink's byte counter for non-streamed records.
    #[tokio::test]
    async fn write_payload_reports_tar_shard_bytes_against_byte_progress() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        let content_a = b"alpha shard content";
        let content_b = b"beta shard content!";
        let mut header_a = tar::Header::new_gnu();
        header_a.set_size(content_a.len() as u64);
        header_a.set_mode(0o644);
        header_a.set_cksum();
        builder
            .append_data(&mut header_a, "a.txt", &content_a[..])
            .unwrap();
        let mut header_b = tar::Header::new_gnu();
        header_b.set_size(content_b.len() as u64);
        header_b.set_mode(0o644);
        header_b.set_cksum();
        builder
            .append_data(&mut header_b, "b.txt", &content_b[..])
            .unwrap();
        let tar_data = builder.into_inner().unwrap();
        let headers = vec![
            make_file_header("a.txt", content_a.len() as u64),
            make_file_header("b.txt", content_b.len() as u64),
        ];

        let byte_progress = ByteProgressSink::new();
        let probe_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Use `from_counter` so we can read the atomic directly
        // for the assertion. Cloning the sink would also work but
        // requires re-exposing a load() — `from_counter` is the
        // cleaner observer pattern.
        let sink_progress = ByteProgressSink::from_counter(std::sync::Arc::clone(&probe_counter));
        let _ = byte_progress; // keep `new()` covered too

        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        )
        .with_byte_progress(sink_progress);

        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data: tar_data,
                skipped: Vec::new(),
            })
            .await
            .unwrap();

        assert_eq!(outcome.files_written, 2);
        let expected = (content_a.len() + content_b.len()) as u64;
        assert_eq!(outcome.bytes_written, expected);
        assert_eq!(
            probe_counter.load(std::sync::atomic::Ordering::Relaxed),
            expected,
            "tar shard byte progress must equal outcome.bytes_written"
        );
    }

    /// c-1b round 2 regression: resume `FileBlock` payloads
    /// also land via `write_payload`. Their `bytes_written`
    /// reflects the bytes seeked-and-written; the byte counter
    /// must see them too.
    #[tokio::test]
    async fn write_payload_reports_file_block_bytes_against_byte_progress() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        // FileBlock writes seek into an existing destination file.
        // Pre-create the target with a placeholder of the right size.
        std::fs::write(dst.join("resume.bin"), vec![0u8; 64]).unwrap();

        let probe_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sink_progress = ByteProgressSink::from_counter(std::sync::Arc::clone(&probe_counter));

        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                preserve_times: false,
                dry_run: false,
                checksum: None,
                resume: false,
                compare_mode: ComparisonMode::SizeMtime,
                ignore_existing: false,
                claims: None,
            },
        )
        .with_byte_progress(sink_progress);

        let block_bytes = vec![0xABu8; 32];
        let outcome = sink
            .write_payload(PreparedPayload::FileBlock {
                name: crate::entry_name::EntryName::from("resume.bin".to_string()),
                offset: 16,
                bytes: block_bytes.clone(),
            })
            .await
            .expect("block write succeeds against pre-created file");

        // FileBlock's outcome.bytes_written reflects bytes
        // landed on disk for this block.
        assert_eq!(outcome.bytes_written, block_bytes.len() as u64);
        assert_eq!(
            probe_counter.load(std::sync::atomic::Ordering::Relaxed),
            block_bytes.len() as u64,
            "FileBlock byte progress must equal outcome.bytes_written"
        );
    }

    // ─── Per-file containment (pfc-2, D-2026-07-30-1) ─────────────────

    /// A destination position blocked by a directory fails exactly that
    /// file: the outcome is `Ok` so the session continues, names the
    /// file, and the next payload of the same run still lands.
    #[tokio::test]
    async fn write_payload_contains_one_files_failure_and_keeps_writing() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("blocked.txt"), b"blocked payload").unwrap();
        std::fs::write(src.join("fine.txt"), b"fine payload").unwrap();
        // A directory where the file belongs: the portable way to make
        // one file's write — and only that one — fail.
        std::fs::create_dir_all(dst.join("blocked.txt")).unwrap();

        let sink = FsTransferSink::new(src, dst.clone(), FsSinkConfig::default());

        let blocked = sink
            .write_payload(PreparedPayload::File(make_file_header("blocked.txt", 15)))
            .await
            .expect("one file's write failure must not fail the session");
        assert_eq!(blocked.files_written, 0);
        assert_eq!(blocked.bytes_written, 0);
        assert_eq!(blocked.files_failed_total, 1);
        assert_eq!(blocked.failures.len(), 1);
        assert_eq!(blocked.failures[0].relative_path, "blocked.txt");
        assert!(
            !blocked.failures[0].reason.is_empty(),
            "a recorded failure carries its reason chain"
        );

        let healthy = sink
            .write_payload(PreparedPayload::File(make_file_header("fine.txt", 12)))
            .await
            .expect("the next file writes normally");
        assert_eq!(healthy.files_written, 1);
        assert_eq!(healthy.files_failed_total, 0);
        assert_eq!(
            std::fs::read(dst.join("fine.txt")).unwrap(),
            b"fine payload"
        );
    }

    /// A streamed receive whose destination cannot be opened fails that
    /// one file — and must still consume its record's bytes, or the next
    /// record would be parsed out of this file's payload.
    #[tokio::test]
    async fn write_file_stream_contains_failure_after_draining_the_record() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(dst.join("blocked.bin")).unwrap();

        let sink = FsTransferSink::new(tmp.path().join("src"), dst, FsSinkConfig::default());
        let header = make_file_header("blocked.bin", 7);
        let mut reader: &[u8] = b"payloadNEXT-RECORD";
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("an unopenable destination is one file's failure");

        assert_eq!(outcome.files_written, 0);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "blocked.bin");
        assert_eq!(
            reader,
            &b"NEXT-RECORD"[..],
            "exactly the failed record's bytes are drained"
        );
    }

    /// A destination that could not be opened never reported a byte to
    /// the live counter (its record is drained with `None`), so the
    /// pfc-4 withdrawal must not fire for it — a withdrawal here would
    /// under-count the files that DID land.
    #[tokio::test]
    async fn write_file_stream_open_failure_withdraws_no_live_bytes() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(dst.join("blocked.bin")).unwrap();

        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(64));
        let sink = FsTransferSink::new(tmp.path().join("src"), dst, FsSinkConfig::default())
            .with_byte_progress(ByteProgressSink::from_counter(std::sync::Arc::clone(
                &counter,
            )));
        let header = make_file_header("blocked.bin", 7);
        let mut reader: &[u8] = b"payload";
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("an unopenable destination is one file's failure");

        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Relaxed),
            64,
            "no bytes were reported for this file, so none come back"
        );
    }

    /// pfc-4 (the pfc-2 landing note's owed byte-accounting item): the
    /// live byte counter is fed chunk-by-chunk DURING the streamed
    /// write, before the metadata tail that can still fail the file. A
    /// failure contained there counts zero bytes for the file in the
    /// outcome — and in the `TransferSummary` built from it — so the
    /// live counter must give the streamed bytes back.
    ///
    /// Windows-only because the tail is only reachable by a real
    /// filesystem refusal: the production routes are a flush failure
    /// (ENOSPC/EIO, not injectable portably) and this one, a named
    /// stream the destination volume refuses. The wire contract caps a
    /// stream name at `MAX_WINDOWS_STREAM_NAME_BYTES` (1,024) while NTFS
    /// stops at 255 characters, so a 300-character name is a legitimate
    /// payload this destination cannot materialize — the refusal lands
    /// exactly where any stream-hostile volume's would. On non-Windows
    /// the same header is refused by `prepare_destination` BEFORE any
    /// byte is reported, which is the drained-open route the test above
    /// pins.
    #[cfg(windows)]
    #[tokio::test]
    async fn write_file_stream_withdraws_live_bytes_when_the_metadata_tail_fails() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default())
                .with_byte_progress(ByteProgressSink::from_counter(std::sync::Arc::clone(
                    &counter,
                )));

        let content = b"stream content";
        let mut header = make_file_header("tail.bin", 7);
        header.windows_metadata = Some(crate::generated::WindowsFileMetadata {
            file_attributes: 0,
            named_streams: vec![crate::generated::WindowsNamedStream {
                name: "s".repeat(300),
                size: content.len() as u64,
                checksum: blake3::hash(content).as_bytes().to_vec(),
                content: content.to_vec(),
            }],
        });
        let mut reader: &[u8] = b"payloadNEXT-RECORD";
        let outcome = sink
            .write_file_stream(&header, &mut reader)
            .await
            .expect("a refused metadata tail is one file's failure");

        assert_eq!(outcome.files_failed_total, 1, "got: {outcome:?}");
        assert_eq!(outcome.bytes_written, 0);
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the live counter must not claim bytes the summary counts as zero"
        );
        // cr-win-1: the refused tail no longer leaves the written bytes in
        // place looking finished.
        assert!(
            !dst.join("tail.bin").exists(),
            "the failed record's target is removed"
        );
    }

    /// Classification boundary: a hostile wire path is a protocol
    /// violation, never one file's failure — it still aborts.
    #[tokio::test]
    async fn write_payload_file_containment_violation_stays_fatal() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let sink = FsTransferSink::new(src, dst, FsSinkConfig::default());
        let err = sink
            .write_payload(PreparedPayload::File(make_file_header("../evil.txt", 4)))
            .await
            .expect_err("path-safety violations stay session-fatal");
        assert!(
            format!("{err:#}").contains("validating file payload path"),
            "expected the path-validation chain; got: {err:#}"
        );
        assert!(!tmp.path().join("evil.txt").exists());
    }

    /// Classification boundary: with the destination root itself
    /// unusable every payload would fail identically, so root
    /// unavailability is session-fatal rather than a per-file failure.
    #[tokio::test]
    async fn write_payload_unusable_destination_root_stays_fatal() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"payload").unwrap();
        // The configured destination root is a regular file: nothing can
        // be written beneath it, for any payload.
        let dst_root = tmp.path().join("root-is-a-file");
        std::fs::write(&dst_root, b"not a directory").unwrap();

        let sink = FsTransferSink::new(src, dst_root.clone(), FsSinkConfig::default());
        let err = sink
            .write_payload(PreparedPayload::File(make_file_header("a.txt", 7)))
            .await
            // The PROPERTY under test: fatal, i.e. `Err`, rather than an `Ok`
            // carrying a contained per-file failure. That distinction is the
            // whole point of the classification boundary.
            .expect_err("an unusable destination root is session-fatal");

        // Deliberately NOT asserting which stage produced the error. The two
        // platforms fail at different points for the same reason — Windows
        // when the parent mkdir is refused, Unix when the containment
        // canonicalize hits ENOTDIR — and pinning one spelling made this a
        // Windows-only guard that failed on Linux for a difference that does
        // not matter. What must hold everywhere is that it is fatal AND that
        // it is about this destination, not some incidental error.
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(&dst_root.display().to_string()) || rendered.contains("a.txt"),
            "the fatal error must name the destination it could not use; got: {rendered}"
        );
    }

    // ─── Volume-level unwritability (cr-pfc2-1) ───────────────────────
    //
    // A read-only filesystem or write-protected medium fails every write
    // of the session identically while the destination root still reads
    // as a live directory — `destination_root_live` alone cannot tell the
    // two apart. Containing those per file is what would let a mirror to
    // a read-only mount exit 0 having written nothing. Synthesized
    // `io::Error` values keep this deterministic: no real read-only
    // mount, no privileged setup, same verdict on every platform.

    /// This platform's numeric spelling of "the volume refuses writes",
    /// pinned here independently of the production constant so the fix
    /// cannot be made vacuous by editing that constant alone.
    #[cfg(unix)]
    const VOLUME_UNWRITABLE_CODE: i32 = 30; // EROFS
    #[cfg(windows)]
    const VOLUME_UNWRITABLE_CODE: i32 = 19; // ERROR_WRITE_PROTECT

    /// One file's write error in the exact `with_context` shape the
    /// sink's write sites hand the classifier.
    fn write_error(source: std::io::Error) -> eyre::Report {
        eyre::Report::new(source).wrap_err("creating /dst/one.bin")
    }

    /// One shard member handed to the fold exactly as a production worker
    /// hands it over: its write result classified against the destination
    /// as it stands at that moment (cr-pfc3-2). Tests that need the
    /// window between the failure and the fold — the root recovering —
    /// call `classify_shard_member` themselves so they can act in it.
    fn classified_member(
        dst_root: &Path,
        relative_path: &str,
        result: Result<(u64, ())>,
    ) -> (String, ClassifiedMember<()>) {
        (
            relative_path.to_string(),
            classify_shard_member(dst_root, relative_path, result.map_err(FailedWrite::from)),
        )
    }

    /// A read-only filesystem is root-wide, so it is refused containment
    /// and stays session-fatal even though the destination root is a
    /// perfectly live directory.
    #[test]
    fn read_only_filesystem_error_refuses_containment() {
        let tmp = tempdir().unwrap();
        assert!(
            destination_root_live(tmp.path(), "one.bin"),
            "fixture must reproduce the dangerous case: a live root"
        );

        let error = write_error(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem));
        assert!(
            !failure_is_containable(tmp.path(), "one.bin", &error),
            "the write-path guards must read a read-only volume as fatal"
        );

        let err = per_file_failure(tmp.path(), "one.bin", error)
            .expect_err("a read-only volume must stay session-fatal");
        assert!(
            format!("{err:#}").contains("creating /dst/one.bin"),
            "the original chain is handed back unchanged; got: {err:#}"
        );
    }

    /// The signature is found by raw OS code too, however deep in the
    /// context chain the `io::Error` sits.
    #[cfg(any(unix, windows))]
    #[test]
    fn write_protected_volume_raw_os_code_refuses_containment() {
        let tmp = tempdir().unwrap();
        let error = eyre::Report::new(std::io::Error::from_raw_os_error(VOLUME_UNWRITABLE_CODE))
            .wrap_err("writing /dst/deep/one.bin")
            .wrap_err("copy deep/one.bin");

        assert!(
            per_file_failure(tmp.path(), "deep/one.bin", error).is_err(),
            "the volume signature is found however deep the chain"
        );
    }

    /// The single-file destination convention (empty wire path — the root
    /// IS the file) takes the other `destination_root_live` branch, and
    /// is refused containment on a read-only volume just the same.
    #[test]
    fn read_only_volume_refuses_containment_for_single_file_destination() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("output.bin");
        assert!(destination_root_live(&dst_root, ""));

        let error = write_error(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem));
        assert!(
            per_file_failure(&dst_root, "", error).is_err(),
            "a read-only volume is fatal for the file-root shape too"
        );
    }

    /// Boundary in the other direction: an ordinary refusal of one path
    /// carries no volume signature and contains exactly as pfc-2 landed.
    #[test]
    fn ordinary_permission_denied_still_contains_one_file() {
        let tmp = tempdir().unwrap();
        let error = write_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied));

        let outcome = per_file_failure(tmp.path(), "denied.bin", error)
            .expect("one denied file is still one file's failure");
        assert_eq!(outcome.files_written, 0);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].relative_path, "denied.bin");
        assert!(
            outcome.failures[0].reason.contains("creating /dst/one.bin"),
            "the recorded reason keeps the chain; got: {}",
            outcome.failures[0].reason
        );
    }

    /// Raw OS codes live in per-platform namespaces: unix 19 is `ENODEV`
    /// and Windows 30 is `ERROR_READ_FAULT`. Reading the other
    /// platform's number as write-protection would turn an ordinary
    /// per-file error into a session abort, so the lists stay cfg-gated.
    #[cfg(any(unix, windows))]
    #[test]
    fn the_other_platforms_code_is_not_a_volume_signal() {
        let tmp = tempdir().unwrap();
        #[cfg(unix)]
        let foreign = 19; // ENODEV here, ERROR_WRITE_PROTECT on Windows
        #[cfg(windows)]
        let foreign = 30; // ERROR_READ_FAULT here, EROFS on unix

        let error = write_error(std::io::Error::from_raw_os_error(foreign));
        assert!(
            per_file_failure(tmp.path(), "one.bin", error).is_ok(),
            "a code from the other platform's namespace must not be read \
             as volume unwritability"
        );
    }

    // ─── Volume exhaustion (cr-pfc3-1) ────────────────────────────────
    //
    // A destination that runs out of room fails every remaining payload
    // of the session exactly as a read-only mount does, while the root
    // still reads as a live directory. Containing those per file is what
    // would let a mirror to a filled volume exit 0 over a demonstrably
    // incomplete backup, so the disk-exhaustion family joins the pfc-2
    // volume classifier. Synthesized `io::Error` values keep this
    // deterministic: no real full volume, no privileged setup, same
    // verdict on every platform.

    /// This platform's numeric spellings of "the volume has no room",
    /// pinned here independently of the production list so the fix cannot
    /// be made vacuous by editing that list alone.
    #[cfg(unix)]
    const VOLUME_FULL_CODES: &[i32] = &[28]; // ENOSPC
    #[cfg(windows)]
    const VOLUME_FULL_CODES: &[i32] = &[112, 39]; // ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL
    #[cfg(not(any(unix, windows)))]
    const VOLUME_FULL_CODES: &[i32] = &[];

    /// Every spelling of exhaustion the classifier must refuse: both
    /// portable kinds plus this platform's raw codes. Where std already
    /// decodes a raw code to one of the kinds (Windows 112 and 39 both
    /// land on `StorageFull`) the kind branch answers first and the raw
    /// entry is the backstop for platforms whose mapping does not name
    /// it — the same division of labour as pfc-2's EROFS entry.
    fn volume_full_signatures() -> Vec<(String, std::io::Error)> {
        let mut signatures = vec![
            (
                "StorageFull kind".to_string(),
                std::io::Error::from(std::io::ErrorKind::StorageFull),
            ),
            (
                "QuotaExceeded kind".to_string(),
                std::io::Error::from(std::io::ErrorKind::QuotaExceeded),
            ),
        ];
        for code in VOLUME_FULL_CODES {
            signatures.push((
                format!("raw os error {code}"),
                std::io::Error::from_raw_os_error(*code),
            ));
        }
        signatures
    }

    /// A full volume — every spelling of it — is refused containment on
    /// the single-file write path and stays session-fatal with its
    /// context chain handed back intact, however deep in that chain the
    /// `io::Error` sits.
    #[test]
    fn volume_exhaustion_refuses_containment_on_the_single_file_path() {
        let tmp = tempdir().unwrap();
        assert!(
            destination_root_live(tmp.path(), "one.bin"),
            "fixture must reproduce the dangerous case: a live root"
        );

        for (label, source) in volume_full_signatures() {
            let error = write_error(source).wrap_err("copy one.bin");
            assert!(
                !failure_is_containable(tmp.path(), "one.bin", &error),
                "{label} must read as volume-level, not one file's failure"
            );

            let err = per_file_failure(tmp.path(), "one.bin", error)
                .expect_err("an exhausted volume must stay session-fatal");
            assert!(
                format!("{err:#}").contains("creating /dst/one.bin"),
                "{label}: the original chain is handed back unchanged; got: {err:#}"
            );
        }
    }

    /// Disk-full numbers live in per-platform namespaces too, and the
    /// collision is sharper than pfc-2's: unix 39 is `ENOTEMPTY`, an
    /// ordinary per-file error, where Windows 39 is
    /// `ERROR_HANDLE_DISK_FULL`; Windows 28 is `ERROR_OUT_OF_PAPER`
    /// where unix 28 is `ENOSPC`. Reading the other platform's number as
    /// exhaustion would abort a whole session over one file, so the
    /// boundary is pinned on both the single-file path and the fold.
    #[cfg(any(unix, windows))]
    #[test]
    fn the_other_platforms_disk_full_codes_are_not_volume_signals() {
        let tmp = tempdir().unwrap();
        // ERROR_DISK_FULL / ERROR_HANDLE_DISK_FULL there; EHOSTDOWN /
        // ENOTEMPTY here.
        #[cfg(unix)]
        let foreign: &[i32] = &[112, 39];
        // ENOSPC there; ERROR_OUT_OF_PAPER here.
        #[cfg(windows)]
        let foreign: &[i32] = &[28];

        for &code in foreign {
            let error = write_error(std::io::Error::from_raw_os_error(code));
            assert!(
                per_file_failure(tmp.path(), "one.bin", error).is_ok(),
                "raw code {code} from the other platform's namespace must \
                 not be read as volume exhaustion"
            );
        }

        let results = vec![
            classified_member(tmp.path(), "landed.txt", Ok((7, ()))),
            classified_member(
                tmp.path(),
                "odd.txt",
                Err(write_error(std::io::Error::from_raw_os_error(foreign[0]))),
            ),
        ];
        let outcome = fold_shard_member_results(results, |()| {})
            .expect("a foreign-namespace code is still one member's failure");
        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "odd.txt");
    }

    /// The reported list is bounded; the total keeps counting past it, so
    /// a catastrophic run stays reportable without unbounded growth.
    #[test]
    fn file_failures_stop_at_the_cap_while_the_total_keeps_counting() {
        let mut outcome = SinkOutcome::default();
        for index in 0..70 {
            outcome.record_failure(format!("f{index}.bin"), "synthetic");
        }
        assert_eq!(outcome.failures.len(), MAX_REPORTED_FILE_FAILURES);
        assert_eq!(outcome.files_failed_total, 70);
        assert_eq!(outcome.failures[0].relative_path, "f0.bin");
        assert_eq!(
            outcome.failures[MAX_REPORTED_FILE_FAILURES - 1].relative_path,
            format!("f{}.bin", MAX_REPORTED_FILE_FAILURES - 1)
        );
        // pfc-3 adapts the identity half of this contract. pfc-2 kept
        // identity only in the capped list, so an overflowed outcome
        // answered `true` for every path — safe, but it would suppress
        // the completions of a tar shard's healthy members whenever the
        // shard failed more than the cap. Identity now lives outside the
        // cap, per outcome, so an overflowed outcome answers exactly. The
        // bound the cap exists for is unchanged: `failures` above.
        assert!(outcome.file_failed("f0.bin"));
        assert!(
            outcome.file_failed(&format!("f{}.bin", MAX_REPORTED_FILE_FAILURES + 3)),
            "a failure past the cap is still named by identity"
        );
        assert!(!outcome.file_failed("never-seen.bin"));
    }

    /// pfc-4 (contract v6): the SENDER caps the list the wire carries at
    /// MAX_REPORTED_FILE_FAILURES while `files_failed_total` stays
    /// exact — one over the cap carries 64 details and a total of 65.
    /// The cap is applied by the conversion itself, not inherited from
    /// whoever filled `failures`, so no producer can put an unbounded
    /// list on the wire.
    #[test]
    fn the_wire_report_is_capped_by_the_sender_while_the_total_stays_exact() {
        let mut outcome = SinkOutcome::default();
        for index in 0..MAX_REPORTED_FILE_FAILURES + 1 {
            outcome.record_failure(format!("f{index}.bin"), format!("reason {index}"));
        }
        assert_eq!(outcome.files_failed_total, 65);
        let wire = outcome.wire_failures();
        assert_eq!(wire.len(), MAX_REPORTED_FILE_FAILURES);
        assert_eq!(wire[0].relative_path, "f0.bin");
        assert_eq!(wire[0].reason, "reason 0");
        assert_eq!(
            wire[MAX_REPORTED_FILE_FAILURES - 1].relative_path,
            format!("f{}.bin", MAX_REPORTED_FILE_FAILURES - 1)
        );

        // An over-long list handed in directly (a future producer that
        // does not build through `record_failure`) is still bounded.
        let mut unbounded = SinkOutcome::default();
        unbounded.failures = (0..MAX_REPORTED_FILE_FAILURES + 10)
            .map(|index| FileFailure {
                relative_path: format!("x{index}.bin"),
                reason: "direct".into(),
                raw_relative_path: None,
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                unread: false,
                same_file_as: None,
                entry_kind: Default::default(),
                link_failure: crate::generated::LinkFailure::None,
            })
            .collect();
        unbounded.files_failed_total = unbounded.failures.len() as u64;
        assert_eq!(
            unbounded.wire_failures().len(),
            MAX_REPORTED_FILE_FAILURES,
            "the conversion re-applies the wire bound"
        );
    }

    /// tonic's default decode limit — the ceiling the closing `Summary`
    /// frame lives under (`transfer_session`'s frame discipline,
    /// D-2026-07-10-1). Restated locally so this module's bound can be
    /// asserted against the thing that actually rejects an oversized
    /// frame, not just against its own constant.
    const TONIC_DECODE_LIMIT_BYTES: usize = 4 * 1024 * 1024;

    /// The encoded cost of a report as its parent summary pays it.
    fn encoded_failures_cost(wire: &[crate::generated::FileFailure]) -> usize {
        use prost::Message as _;

        wire.iter()
            .map(|entry| entry.encoded_len() + WIRE_FAILURE_ENVELOPE_BYTES)
            .sum()
    }

    /// Build the summary exactly as the session's single construction
    /// site does (`transfer_session::run_session`): the exact total plus
    /// the sender-bounded list.
    fn wire_summary(outcome: &SinkOutcome) -> crate::generated::TransferSummary {
        crate::generated::TransferSummary {
            failed_paths_raw: Vec::new(),
            source_ticket: Vec::new(),
            files_transferred: 3,
            bytes_transferred: 4096,
            entries_deleted: 0,
            in_stream_carrier_used: true,
            files_resumed: 0,
            files_failed: outcome.files_failed_total,
            failures: outcome.wire_failures(),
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
        }
    }

    /// cr-pfc4-2: the entry-count cap bounds entries, not BYTES. 64
    /// near-maximum path+reason strings encode to megabytes, and the
    /// report rides one `Summary` frame under tonic's 4 MiB decode
    /// limit — so an unbounded report does not degrade the report, it
    /// makes the peer reject the frame and the session that successfully
    /// contained its failures fault at the very end with no summary at
    /// all.
    ///
    /// The fixture is the observable failure: 70 entries whose paths sit
    /// at the Windows extended-length ceiling and whose reasons are
    /// 64 KiB eyre chains. Pre-fix that summary encodes to ~6 MiB.
    #[test]
    fn the_wire_report_stays_far_under_the_summary_frame_limit() {
        use prost::Message as _;

        // Near-maximum by construction, not by taste: 32_767 bytes is
        // the Windows extended-length path ceiling, and a deep
        // `with_context` chain over such a path is how a reason grows.
        let deep_dir = "d".repeat(32_767);
        let long_chain = "x".repeat(64 * 1024);
        let mut outcome = SinkOutcome::written(3, 4096);
        for index in 0..MAX_REPORTED_FILE_FAILURES + 6 {
            outcome.record_failure(
                format!("{deep_dir}/f{index}.bin"),
                format!("synthetic {index}: {long_chain}"),
            );
        }
        assert_eq!(
            outcome.files_failed_total,
            (MAX_REPORTED_FILE_FAILURES + 6) as u64,
            "the exact total survives every bound"
        );

        // The unbounded report is what the frame would have had to
        // carry — the fixture must genuinely blow the limit, or this
        // test proves nothing.
        let unbounded: usize = outcome
            .failures
            .iter()
            .map(|failure| {
                failure.relative_path.len() + failure.reason.len() + 2 * WIRE_FAILURE_ENVELOPE_BYTES
            })
            .sum();
        assert!(
            unbounded > TONIC_DECODE_LIMIT_BYTES,
            "fixture must exceed the frame limit unbounded to exercise the fix (got {unbounded})"
        );

        let summary = wire_summary(&outcome);
        let carried = encoded_failures_cost(&summary.failures);
        assert!(
            carried <= MAX_WIRE_FAILURES_ENCODED_BYTES,
            "the aggregate byte budget bounds the report (got {carried})"
        );
        assert!(
            summary.encoded_len() < TONIC_DECODE_LIMIT_BYTES,
            "the whole summary frame must clear the decode limit (got {})",
            summary.encoded_len()
        );

        // A bounded report is still a REPORT: the count alone names
        // nothing an operator can act on.
        assert!(
            !summary.failures.is_empty(),
            "a non-zero count must ship at least one named failure"
        );
        assert!(
            summary.failures.len() < MAX_REPORTED_FILE_FAILURES,
            "these entries are long enough that the byte budget binds \
             before the count cap (got {})",
            summary.failures.len()
        );
        // Order-preserving prefix, with both truncation directions doing
        // their job: the reason's head says what happened, the path's
        // tail says to which file.
        assert!(summary.failures[0].reason.starts_with("synthetic 0: x"));
        assert!(summary.failures[0].reason.ends_with(TRUNCATION_MARKER));
        assert!(summary.failures[0].relative_path.ends_with("/f0.bin"));
        assert!(summary.failures[0]
            .relative_path
            .starts_with(TRUNCATION_MARKER));
        for entry in &summary.failures {
            assert!(entry.relative_path.len() <= MAX_FAILURE_PATH_BYTES);
            assert!(entry.reason.len() <= MAX_FAILURE_REASON_BYTES);
        }

        // The exact count is what tells the operator files are missing;
        // it is never the list's length.
        assert_eq!(
            summary.files_failed,
            (MAX_REPORTED_FILE_FAILURES + 6) as u64
        );
    }

    /// The bound is a BYTE bound applied to UTF-8 text, so every cut
    /// lands on a char boundary — a byte-sliced multibyte edge is not
    /// valid UTF-8, and a protobuf `string` field may not carry it.
    #[test]
    fn report_string_bounds_cut_on_char_boundaries() {
        let crab = "🦀"; // 4 bytes
        let two_byte = "é"; // 2 bytes

        let mut outcome = SinkOutcome::default();
        outcome.record_failure(
            format!("{}/tärget.bin", crab.repeat(20_000)),
            two_byte.repeat(20_000),
        );
        let wire = outcome.wire_failures();
        assert_eq!(wire.len(), 1);

        assert!(wire[0].reason.len() <= MAX_FAILURE_REASON_BYTES);
        assert!(wire[0].reason.ends_with(TRUNCATION_MARKER));
        assert!(
            wire[0]
                .reason
                .trim_end_matches(TRUNCATION_MARKER)
                .chars()
                .all(|c| c == 'é'),
            "no character survived half-cut"
        );

        assert!(wire[0].relative_path.len() <= MAX_FAILURE_PATH_BYTES);
        assert!(wire[0].relative_path.starts_with(TRUNCATION_MARKER));
        assert!(
            wire[0].relative_path.ends_with("/tärget.bin"),
            "the tail names the file, so the tail is what survives"
        );
        assert!(
            wire[0]
                .relative_path
                .trim_start_matches(TRUNCATION_MARKER)
                .chars()
                .all(|c| c == '🦀' || "/tärget.bin".contains(c)),
            "no character survived half-cut"
        );

        // Every bound, including ones smaller than the marker itself, at
        // every awkward offset inside a multibyte run: the byte bound is
        // honored and the result is always valid UTF-8 (a `String`
        // cannot be otherwise, so a mid-character cut would panic here).
        let multibyte = format!("{}{}", crab.repeat(8), two_byte.repeat(8));
        for max_bytes in 0..=multibyte.len() + 4 {
            let head = bounded_head(&multibyte, max_bytes);
            let tail = bounded_tail(&multibyte, max_bytes);
            assert!(
                head.len() <= max_bytes,
                "head bound honored at {max_bytes} (got {})",
                head.len()
            );
            assert!(
                tail.len() <= max_bytes,
                "tail bound honored at {max_bytes} (got {})",
                tail.len()
            );
            assert!(
                multibyte.contains(head.trim_end_matches(TRUNCATION_MARKER)),
                "the kept head is a whole-character prefix of the input"
            );
            assert!(
                multibyte.contains(tail.trim_start_matches(TRUNCATION_MARKER)),
                "the kept tail is a whole-character suffix of the input"
            );
        }
    }

    /// The bounds must be invisible to every report a real run produces:
    /// an ordinary failure reaches the wire byte-identically, marker-free
    /// and round-trippable. A bound that rewrote ordinary reasons would
    /// be a regression in the surface it exists to protect.
    #[test]
    fn an_ordinary_report_passes_through_byte_identical() {
        let mut outcome = SinkOutcome::written(2, 20);
        outcome.record_failure(
            "dir/sub/one.bin",
            "copy dir/sub/one.bin: Access is denied. (os error 5)",
        );
        outcome.record_failure("", "creating C:\\dst: The system cannot find the path");

        let wire = outcome.wire_failures();
        assert_eq!(wire.len(), 2);
        for (entry, record) in wire.iter().zip(outcome.failures.iter()) {
            assert_eq!(entry.relative_path, record.relative_path);
            assert_eq!(entry.reason, record.reason);
            assert!(!entry.relative_path.contains(TRUNCATION_MARKER));
            assert!(!entry.reason.contains(TRUNCATION_MARKER));
            assert_eq!(&FileFailure::from_wire(entry), record);
        }
        assert_eq!(outcome.files_failed_total, 2);
        // The empty-path convention (the destination root IS the file)
        // must not acquire a marker either.
        assert_eq!(wire[1].relative_path, "");
    }

    /// The wire form round-trips both fields, so a peer's report reads
    /// back into the in-memory shape the local summary carries.
    #[test]
    fn a_file_failure_round_trips_its_wire_form() {
        let failure = FileFailure {
            relative_path: "dir/one.bin".into(),
            reason: "write dir/one.bin: Access is denied".into(),
            raw_relative_path: None,
            left_in_place: false,
            path_shortened: false,
            left_unknown: false,
            unread: false,
            same_file_as: None,
            entry_kind: Default::default(),
            link_failure: crate::generated::LinkFailure::None,
        };
        assert_eq!(FileFailure::from_wire(&failure.to_wire()), failure);
    }

    /// cr-ssc1-1 flipped pfc-2's rule: merging now CARRIES per-payload
    /// identity (the mirror pass needs the exact, uncapped failed set to
    /// shield destination subtrees), so a merged outcome answers per
    /// path — `b.bin` failed, `a.bin` did not. The conservative
    /// every-path answer remains only for an outcome whose total exceeds
    /// the identity it holds (a wire-decoded summary past the report
    /// cap).
    #[test]
    fn a_merged_outcome_answers_per_path_because_identity_is_carried() {
        let mut total = SinkOutcome::written(1, 10);
        let mut other = SinkOutcome::default();
        other.record_failure("b.bin", "synthetic");
        total.merge(&other);

        assert_eq!(total.files_failed_total, 1);
        assert!(total.file_failed("b.bin"));
        assert!(
            !total.file_failed("a.bin"),
            "identity is merged, so the merged answer is exact"
        );
        assert!(total.failed_names().contains("b.bin".as_bytes()));
    }

    /// Merging holds the same bound and sums both totals, so the
    /// pipeline-wide total cannot grow without limit either.
    #[test]
    fn merging_failures_respects_the_cap_and_sums_totals() {
        let mut total = SinkOutcome::written(1, 10);
        for index in 0..40 {
            total.record_failure(format!("a{index}.bin"), "first member");
        }
        let mut other = SinkOutcome::written(2, 20);
        for index in 0..40 {
            other.record_failure(format!("b{index}.bin"), "second member");
        }
        total.merge(&other);

        assert_eq!(total.files_written, 3);
        assert_eq!(total.bytes_written, 30);
        assert_eq!(total.failures.len(), MAX_REPORTED_FILE_FAILURES);
        assert_eq!(total.files_failed_total, 80);
        assert_eq!(total.failures[40].relative_path, "b0.bin");
    }

    /// A resume block that cannot be patched fails its file once, and the
    /// completion record must not stamp it: a stamped partial would read
    /// as converged on every later compare instead of resuming.
    #[tokio::test]
    async fn failed_resume_block_fails_once_and_blocks_finalization() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        // A directory at the resumed file's path blocks the patch.
        std::fs::create_dir_all(dst.join("resume.bin")).unwrap();

        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        for offset in [0u64, 32] {
            let outcome = sink
                .write_payload(PreparedPayload::FileBlock {
                    name: crate::entry_name::EntryName::from("resume.bin".to_string()),
                    offset,
                    bytes: vec![0xABu8; 32],
                })
                .await
                .expect("a block that cannot be patched is one file's failure");
            assert_eq!(
                outcome.files_failed_total, 0,
                "a resumed file is reported once, at its completion record"
            );
        }

        let complete = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("resume.bin".to_string()),
                total_size: 64,
                mtime_seconds: 1_700_000_000,
                permissions: 0o644,
                windows_metadata: None,
            })
            .await
            .expect("the completion record reports, it does not fault");
        assert_eq!(complete.files_written, 0);
        assert_eq!(complete.files_failed_total, 1);
        assert_eq!(complete.failures.len(), 1);
        assert_eq!(complete.failures[0].relative_path, "resume.bin");
        assert!(
            dst.join("resume.bin").is_dir(),
            "the finalization must not have run against the blocked path"
        );
    }

    // ─── Tar-shard per-member containment (pfc-3) ─────────────────────
    //
    // A shard is many files in one payload. Before pfc-3 the rayon
    // writers folded `result?`, so the first member the destination
    // refused abandoned every other member of the shard and faulted the
    // session (audit-17). Structural and containment failures of the
    // shard itself still short-circuit above the writers, and the
    // cr-pfc2-1 classifier still decides what "one member's failure"
    // means.

    /// Build an in-memory tar shard and the manifest headers describing
    /// it, in the exact shape `PreparedPayload::TarShard` carries.
    fn shard_payload(members: &[(&str, &[u8])]) -> (Vec<FileHeader>, Vec<u8>) {
        let mut builder = tar::Builder::new(Vec::new());
        for (rel, contents) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, rel, *contents).unwrap();
        }
        let data = builder.into_inner().unwrap();
        let headers = members
            .iter()
            .map(|(rel, contents)| make_file_header(rel, contents.len() as u64))
            .collect();
        (headers, data)
    }

    /// audit-17 regression: one shard member the destination filesystem
    /// refuses is contained as that member's failure, and the rest of the
    /// shard still lands. The field failure was `create_dir_all` inside
    /// this parallel-write closure returning `Invalid argument` for a
    /// name the destination could not represent, ~88k entries into a
    /// copy; a regular file sitting where the member's parent directory
    /// belongs is the portable stand-in — the same mkdir, refused for a
    /// different reason.
    #[tokio::test]
    async fn tar_shard_member_with_an_unmakeable_parent_fails_alone() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        // A regular file occupies the directory the blocked member needs.
        std::fs::write(dst.join("cache"), b"not a directory").unwrap();

        let (headers, data) = shard_payload(&[
            ("before.txt", b"before"),
            ("cache/blocked.txt", b"blocked"),
            ("after.txt", b"after!"),
        ]);
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data,
                skipped: Vec::new(),
            })
            .await
            .expect("one member's failure must not abort the whole shard");

        assert_eq!(outcome.files_written, 2);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].relative_path, "cache/blocked.txt");
        assert!(
            !outcome.failures[0].reason.is_empty(),
            "a recorded member failure carries its reason chain"
        );
        assert!(outcome.file_failed("cache/blocked.txt"));
        assert!(!outcome.file_failed("before.txt"));
        assert_eq!(std::fs::read(dst.join("before.txt")).unwrap(), b"before");
        assert_eq!(std::fs::read(dst.join("after.txt")).unwrap(), b"after!");
    }

    /// pfc-3 cap identity: a shard that fails more members than the
    /// report can carry still names its healthy members as landed, so
    /// their completions are never suppressed. The carried details stay
    /// capped and the total stays exact.
    #[tokio::test]
    async fn tar_shard_past_the_report_cap_still_completes_its_healthy_members() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let blocked: Vec<String> = (0..MAX_REPORTED_FILE_FAILURES + 6)
            .map(|index| format!("blocked{index}.txt"))
            .collect();
        // A directory where each blocked member's file belongs: the
        // portable way to fail exactly those members and no others.
        for rel in &blocked {
            std::fs::create_dir_all(dst.join(rel)).unwrap();
        }
        let healthy = ["healthy-a.txt", "healthy-b.txt"];
        let mut members: Vec<(&str, &[u8])> = blocked
            .iter()
            .map(|rel| (rel.as_str(), &b"x"[..]))
            .collect();
        members.extend(healthy.iter().map(|rel| (*rel, &b"landed"[..])));
        let (headers, data) = shard_payload(&members);

        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data,
                skipped: Vec::new(),
            })
            .await
            .expect("a shard past the report cap is still not a session failure");

        assert_eq!(outcome.files_written, healthy.len());
        assert_eq!(outcome.files_failed_total, blocked.len() as u64);
        assert_eq!(
            outcome.failures.len(),
            MAX_REPORTED_FILE_FAILURES,
            "carried details stay bounded"
        );
        for rel in &blocked {
            assert!(outcome.file_failed(rel), "{rel} failed and must say so");
        }
        for rel in healthy {
            assert!(
                !outcome.file_failed(rel),
                "{rel} landed; a shard past the cap must not suppress its \
                 healthy members' completions"
            );
            assert_eq!(std::fs::read(dst.join(rel)).unwrap(), b"landed");
        }
    }

    /// The probed writer is a second, separately-coded rayon path (the
    /// otp-12 timing instrumentation). It contains a member failure the
    /// same way the probe-less one does.
    #[tokio::test]
    async fn probed_tar_shard_writer_contains_one_members_failure() {
        use crate::remote::transfer::session_phase::SessionPhaseRole;
        use crate::remote::transfer::small_file_probe::{SmallFileCarrier, SmallFileProbe};

        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        // A directory where the blocked member's file belongs.
        std::fs::create_dir_all(dst.join("blocked.txt")).unwrap();

        let probe = SmallFileProbe::capture("pfc-3", |_report| {})
            .bind(
                None,
                SessionPhaseRole::Destination,
                SessionPhaseRole::Source,
                SmallFileCarrier::Tcp,
            )
            .expect("a capturing probe binds");
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default())
                .with_small_file_probe(Some(probe));

        let (headers, data) = shard_payload(&[("blocked.txt", b"blocked"), ("fine.txt", b"fine")]);
        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data,
                skipped: Vec::new(),
            })
            .await
            .expect("the probed writer contains a member failure too");

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "blocked.txt");
        assert!(!outcome.file_failed("fine.txt"));
        assert_eq!(std::fs::read(dst.join("fine.txt")).unwrap(), b"fine");
    }

    /// Classification boundary: a shard whose tar will not parse failed
    /// structurally, as a whole record — no member owns that error, so it
    /// stays session-fatal.
    #[tokio::test]
    async fn tar_shard_structural_parse_failure_stays_fatal() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());

        let err = sink
            .write_payload(PreparedPayload::TarShard {
                headers: vec![make_file_header("a.txt", 5)],
                data: vec![0x41u8; 2048], // not a tar
                skipped: Vec::new(),
            })
            .await
            .expect_err("a shard that will not parse is session-fatal");
        assert!(
            format!("{err:#}").contains("tar shard"),
            "expected the shard-structural chain; got: {err:#}"
        );
        assert_eq!(
            std::fs::read_dir(&dst).unwrap().count(),
            0,
            "a shard that never parsed writes nothing"
        );
    }

    /// Classification boundary: a shard entry that escapes the
    /// destination root is a containment violation (R47-F1 class), never
    /// one member's failure. Hand-crafted bytes because the tar builder
    /// refuses to write a traversal path — the same technique
    /// `tar_safety`'s own traversal test uses.
    #[tokio::test]
    async fn tar_shard_traversal_entry_stays_fatal() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let (_, mut data) = shard_payload(&[("aaaaaaaaa.txt", b"pwn")]);
        let bad_name = b"../escape.txt\0";
        data[..bad_name.len()].copy_from_slice(bad_name);
        let mut sum: u32 = 0;
        for (index, byte) in data[..512].iter().enumerate() {
            sum += if (148..156).contains(&index) {
                0x20
            } else {
                *byte as u32
            };
        }
        data[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

        let sink = FsTransferSink::new(tmp.path().join("src"), dst, FsSinkConfig::default());
        let err = sink
            .write_payload(PreparedPayload::TarShard {
                headers: vec![make_file_header("../escape.txt", 3)],
                data,
                skipped: Vec::new(),
            })
            .await
            .expect_err("a traversal entry is a containment violation, not a member failure");
        assert!(
            format!("{err:#}")
                .to_lowercase()
                .contains("validating tar shard entry"),
            "expected the path-validation chain; got: {err:#}"
        );
        assert!(!tmp.path().join("escape.txt").exists());
    }

    /// cr-pfc2-1 inside the shard fold: a member whose write failed
    /// because the volume refuses writes is not that member's failure —
    /// every other member fails identically — so the shard returns `Err`
    /// even though its other members landed. Synthesized `io::Error`
    /// values keep this deterministic, as in the pfc-2 tests above.
    #[test]
    fn tar_shard_member_on_a_read_only_volume_stays_fatal() {
        let tmp = tempdir().unwrap();
        let results = vec![
            classified_member(tmp.path(), "landed.txt", Ok((7, ()))),
            classified_member(
                tmp.path(),
                "refused.txt",
                Err(write_error(std::io::Error::from(
                    std::io::ErrorKind::ReadOnlyFilesystem,
                ))),
            ),
        ];

        let err = fold_shard_member_results(results, |()| {})
            .expect_err("a volume-level refusal inside a shard stays session-fatal");
        assert!(
            format!("{err:#}").contains("creating /dst/one.bin"),
            "the original chain is handed back unchanged; got: {err:#}"
        );
    }

    /// cr-pfc3-1 inside the shard fold — the path the finding names as
    /// the dangerous one: a destination that fills mid-shard fails every
    /// remaining member, so a member's out-of-space error is not that
    /// member's failure and the shard returns `Err` even though earlier
    /// members landed. Both kinds and this platform's raw codes are
    /// checked, since the fold shares one classifier with the
    /// single-file paths and must never drift from it.
    #[test]
    fn tar_shard_member_on_an_exhausted_volume_stays_fatal() {
        let tmp = tempdir().unwrap();
        for (label, source) in volume_full_signatures() {
            let results = vec![
                classified_member(tmp.path(), "landed.txt", Ok((7, ()))),
                classified_member(tmp.path(), "refused.txt", Err(write_error(source))),
                classified_member(tmp.path(), "never-tried.txt", Ok((3, ()))),
            ];

            let err = fold_shard_member_results(results, |()| {})
                .expect_err("an exhausted volume inside a shard stays session-fatal");
            assert!(
                format!("{err:#}").contains("creating /dst/one.bin"),
                "{label}: the member's chain is handed back unchanged; got: {err:#}"
            );
        }
    }

    /// Boundary the other way: an ordinary refusal of one member's own
    /// path carries no volume signature and is contained, with the
    /// shard's healthy members counted.
    #[test]
    fn tar_shard_member_denied_by_its_own_path_is_contained() {
        let tmp = tempdir().unwrap();
        let results = vec![
            classified_member(tmp.path(), "landed.txt", Ok((7, ()))),
            classified_member(
                tmp.path(),
                "denied.txt",
                Err(write_error(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                ))),
            ),
        ];

        let outcome = fold_shard_member_results(results, |()| {})
            .expect("one denied member is still one member's failure");
        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 7);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "denied.txt");
        assert!(!outcome.file_failed("landed.txt"));
    }

    // ─── Classify where the failure happened (cr-pfc3-2) ───────────────
    //
    // `failure_is_containable` probes live destination state, so the
    // verdict is only sound while the destination is still in the state
    // the failing write saw. Classifying a shard's members after every
    // worker finished is a time-of-check/time-of-use split: an SMB root
    // that dropped mid-shard and reconnected before the fold — or was
    // recreated — had its root-caused member errors reclassified as
    // per-file, and the mirror finished "incomplete" over a destination
    // that had actually died.
    //
    // The recovery is what makes this deterministic: no threads and no
    // timing window are needed. The verdict is taken by the production
    // classifier against a dead root, the root is then restored, and only
    // then does the fold run — the exact sequence the pre-fix fold
    // observed, with the failure and the fold seeing opposite root states.

    /// One shard member in the shape the rayon writers hand
    /// `write_shard_member`, so a member error in these tests is produced
    /// by the real production writer rather than synthesized.
    fn shard_member(
        dst_root: &Path,
        rel: &str,
        contents: &[u8],
    ) -> crate::remote::transfer::tar_safety::ExtractedFile {
        crate::remote::transfer::tar_safety::ExtractedFile {
            rel: rel.to_string(),
            dest_path: dst_root.join(rel),
            raw: None,
            contents: contents.to_vec(),
            mtime: None,
            permissions: None,
            size: contents.len() as u64,
            windows_metadata: None,
        }
    }

    /// A regular file where the destination root belongs: the portable,
    /// unprivileged stand-in for "the root is gone" — it fails every
    /// member identically and `destination_root_live` reads it as dead,
    /// exactly as a vanished SMB mount.
    fn kill_root(dst_root: &Path) {
        if dst_root.is_dir() {
            std::fs::remove_dir_all(dst_root).unwrap();
        }
        std::fs::write(dst_root, b"the destination root is not a directory").unwrap();
        assert!(
            !destination_root_live(dst_root, "one.bin"),
            "fixture must reproduce the dangerous case: a dead root"
        );
    }

    /// The root comes back — the reconnect (or recreate) that used to
    /// launder a dead-root shard into per-file failures.
    fn revive_root(dst_root: &Path) {
        std::fs::remove_file(dst_root).unwrap();
        std::fs::create_dir(dst_root).unwrap();
        assert!(
            destination_root_live(dst_root, "one.bin"),
            "the fold must run against a live root or this proves nothing"
        );
    }

    /// cr-pfc3-2: a member whose write failed while the destination root
    /// was dead stays session-fatal even though the root is live again by
    /// the time the shard is folded. Pre-fix the fold called
    /// `failure_is_containable` itself, so this same sequence contained
    /// the root's failure as one member's own and the shard reported
    /// success-with-a-skip.
    #[test]
    fn a_member_that_failed_on_a_dead_root_stays_fatal_after_the_root_recovers() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("root");
        kill_root(&dst_root);

        // The real member writer, failing for the real reason.
        let member = shard_member(&dst_root, "deep/one.bin", b"payload");
        let written =
            write_shard_member(&member, false, false, None, &crate::claims::Claimer::none())
                .map(|bytes| (bytes, ()));
        let chain = format!(
            "{:#}",
            written
                .as_ref()
                .map_err(|failed| &failed.error)
                .expect_err("a dead root must fail the member write")
        );
        // The worker's verdict, taken while the root is still dead.
        let verdict = classify_shard_member(&dst_root, &member.rel, written);

        revive_root(&dst_root);

        let err = fold_shard_member_results(vec![(member.rel.clone(), verdict)], |()| {})
            .expect_err("a root that died during the write stays session-fatal");
        assert_eq!(
            format!("{err:#}"),
            chain,
            "the failing member's chain is handed back unchanged"
        );
    }

    /// The same window, with healthy members either side: the shard is
    /// still fatal and the recovered root does not turn the dead-root
    /// error into a recorded per-member failure.
    #[test]
    fn a_dead_root_verdict_is_fatal_even_beside_members_that_landed() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("root");
        std::fs::create_dir(&dst_root).unwrap();

        // One member lands while the root is alive.
        let landed = shard_member(&dst_root, "landed.bin", b"landed!");
        let landed_result =
            write_shard_member(&landed, false, false, None, &crate::claims::Claimer::none())
                .map(|bytes| (bytes, ()));
        assert!(
            landed_result.is_ok(),
            "the fixture's healthy member must actually land"
        );
        let landed_verdict = classify_shard_member(&dst_root, &landed.rel, landed_result);

        // Then the root dies under a concurrent member.
        kill_root(&dst_root);
        let refused = shard_member(&dst_root, "refused.bin", b"refused");
        let refused_result = write_shard_member(
            &refused,
            false,
            false,
            None,
            &crate::claims::Claimer::none(),
        )
        .map(|bytes| (bytes, ()));
        assert!(
            refused_result.is_err(),
            "the member must fail against the dead root"
        );
        let refused_verdict = classify_shard_member(&dst_root, &refused.rel, refused_result);

        revive_root(&dst_root);

        assert!(
            fold_shard_member_results(
                vec![
                    (landed.rel.clone(), landed_verdict),
                    (refused.rel.clone(), refused_verdict),
                ],
                |()| {},
            )
            .is_err(),
            "a dead-root member is session-fatal however many members landed"
        );
    }

    /// The boundary in the other direction, which is what keeps the fix
    /// honest: a verdict of "this member's own failure", taken while the
    /// root was live, is still contained when the root dies before the
    /// fold. The recorded verdict is honored in both directions — the
    /// fold neither re-derives a contained verdict into a fatal one nor
    /// the reverse — so a fix that simply called everything fatal would
    /// fail here.
    #[test]
    fn a_member_denied_under_a_live_root_stays_contained_if_the_root_dies_later() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("root");
        std::fs::create_dir(&dst_root).unwrap();

        let results = vec![
            classified_member(&dst_root, "landed.txt", Ok((7, ()))),
            classified_member(
                &dst_root,
                "denied.txt",
                Err(write_error(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                ))),
            ),
        ];

        // The root dies after every member's verdict is recorded. The
        // next payload of the session will see it; this shard's members
        // were judged when their writes happened.
        kill_root(&dst_root);

        let outcome = fold_shard_member_results(results, |()| {})
            .expect("a verdict taken under a live root stays that member's failure");
        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 7);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "denied.txt");
    }

    /// A volume-exhaustion member error is refused containment at the
    /// moment of classification too (cr-pfc3-1 rides the same seam), and
    /// no later state of the destination can launder it: the root is live
    /// throughout, so only the recorded verdict can make this fatal.
    #[test]
    fn a_volume_exhaustion_verdict_survives_the_fold() {
        let tmp = tempdir().unwrap();
        for (label, source) in volume_full_signatures() {
            let results = vec![
                classified_member(tmp.path(), "landed.txt", Ok((7, ()))),
                classified_member(tmp.path(), "refused.txt", Err(write_error(source))),
            ];
            assert!(
                destination_root_live(tmp.path(), "refused.txt"),
                "{label}: the root stays live, so the verdict is the only signal"
            );

            let err = fold_shard_member_results(results, |()| {})
                .expect_err("an exhausted volume stays session-fatal through the fold");
            assert!(
                format!("{err:#}").contains("creating /dst/one.bin"),
                "{label}: the member's chain is handed back unchanged; got: {err:#}"
            );
        }
    }

    /// Records every warn the `log` facade emits. The facade takes one
    /// backend per process, so this one is installed once and read by the
    /// test that needs it; other tests assert nothing about logging.
    static CAPTURED_WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    struct CaptureWarnings;

    impl log::Log for CaptureWarnings {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Warn
        }

        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                CAPTURED_WARNINGS
                    .lock()
                    .expect("captured-warnings lock poisoned")
                    .push(record.args().to_string());
            }
        }

        fn flush(&self) {}
    }

    /// A contained failure's only surface until the summary carries the
    /// report is its log line: a file that is skipped without a word is
    /// indistinguishable from a transferred one.
    #[test]
    fn a_contained_failure_is_logged_with_its_path_and_reason() {
        log::set_logger(&CaptureWarnings).expect("no other log backend in the lib tests");
        log::set_max_level(log::LevelFilter::Warn);

        let outcome = SinkOutcome::failed("logged/one.bin", "access is denied");
        assert_eq!(outcome.files_failed_total, 1);

        let logged = CAPTURED_WARNINGS
            .lock()
            .expect("captured-warnings lock poisoned");
        assert!(
            logged
                .iter()
                .any(|line| line.contains("logged/one.bin") && line.contains("access is denied")),
            "expected a warn naming the failed file and its reason; got: {logged:?}"
        );
    }
}

#[cfg(test)]
mod ssc3_tests {
    //! SOURCE_SIDE_CONTAINMENT ssc-3: the sink-level halves of
    //! retraction — the RAII guard on a dropped record writer, and the
    //! relay forwarding a failed terminator downstream.
    use super::*;
    use crate::buffer::BufferPool;
    use crate::remote::transfer::pipeline::execute_receive_pipeline;
    use crate::remote::transfer::source::FsTransferSource;
    use tokio::net::{TcpListener, TcpStream};

    fn header(rel: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: rel.to_string(),
            size,
            mtime_seconds: 0,
            permissions: 0o644,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    /// A record writer dropped without `commit` — cancellation by drop
    /// (`abort_on_drop`), an adjacent task failure — removes the partial
    /// it created, so no truncated file is left looking finished.
    #[tokio::test]
    async fn dropping_an_uncommitted_record_writer_removes_the_partial() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(src, dst.clone(), FsSinkConfig::default());
        let mut writer = sink.begin_record(&header("part.bin", 100)).await.unwrap();
        writer.write(b"partial bytes").await.unwrap();
        assert!(
            dst.join("part.bin").exists(),
            "the in-place partial exists mid-record"
        );
        drop(writer);
        assert!(
            !dst.join("part.bin").exists(),
            "the guard must remove the partial when the writer is dropped uncommitted"
        );
    }

    /// The relay sink (`DataPlaneSink` as a `RecordWriter` producer)
    /// forwards an upstream failed terminator downstream as a failed
    /// status: the downstream destination discards its partial and
    /// reports the same file with the same reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_forwards_a_failed_terminator_downstream() {
        let tmp = tempfile::tempdir().unwrap();
        let up_src = tmp.path().join("up_src");
        let up_dst = tmp.path().join("up_dst");
        let down_src = tmp.path().join("down_src");
        let down_dst = tmp.path().join("down_dst");
        for d in [&up_src, &up_dst, &down_src, &down_dst] {
            std::fs::create_dir_all(d).unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let downstream_dst = down_dst.clone();
        let downstream = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
                down_src,
                downstream_dst,
                FsSinkConfig::default(),
            ));
            execute_receive_pipeline(&mut sock, sink, None).await
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let pool = Arc::new(BufferPool::new(64 * 1024, 4, None));
        let session = DataPlaneSession::from_stream(client, false, 64 * 1024, 1, pool).await;
        let relay = DataPlaneSink::new(session, Arc::new(FsTransferSource::new(up_src)), up_dst);
        {
            let mut writer = relay
                .begin_record(&header("relayed.bin", 1000))
                .await
                .unwrap();
            writer.write(&[7u8; 300]).await.unwrap();
            let outcome = writer
                .abort("source: read error: upstream died")
                .await
                .unwrap();
            assert_eq!(outcome.files_failed_total, 1);
        }
        relay.finish().await.unwrap();
        drop(relay);

        let outcome = downstream
            .await
            .unwrap()
            .expect("downstream receive completes");
        assert_eq!(outcome.files_written, 0);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures[0].relative_path, "relayed.bin");
        assert_eq!(
            outcome.failures[0].reason,
            "source: read error: upstream died"
        );
        assert!(
            !down_dst.join("relayed.bin").exists(),
            "the downstream partial must be discarded"
        );
    }
}

/// cr-fix2-2: an outcome that counts failures it cannot name never
/// reports its retry set as exact.
#[cfg(test)]
mod cr_fix2_2_tests {
    use super::SinkOutcome;

    #[test]
    fn unnamed_failures_make_the_wire_retry_set_inexact() {
        let mut outcome = SinkOutcome::default();
        outcome.record_failure("a.txt", "source: missing at retry");
        let (paths, truncated) = outcome.wire_failed_paths();
        assert_eq!(paths, vec!["a.txt".to_string()]);
        assert!(!truncated, "a fully named set is exact");
        assert!(!outcome.has_unnamed_failures());

        outcome.record_unnamed_failures(2);
        assert!(outcome.has_unnamed_failures());
        let (paths, truncated) = outcome.wire_failed_paths();
        assert_eq!(
            paths,
            vec!["a.txt".to_string()],
            "the named path still travels"
        );
        assert!(
            truncated,
            "two counted-but-unnamed failures must mark the set truncated"
        );
    }
}

/// cr-win-1: a write that fails after touching its in-place target never
/// leaves one that a later compare could take for a finished copy.
#[cfg(test)]
mod cr_win_1_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    fn make_file_header(rel: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: rel.to_string(),
            size,
            permissions: 0o644,
            ..FileHeader::default()
        }
    }

    fn local_sink(src: &Path, dst: &Path) -> FsTransferSink {
        FsTransferSink::new(
            src.to_path_buf(),
            dst.to_path_buf(),
            FsSinkConfig::default(),
        )
    }

    /// Installs a metadata-tail fault for every destination under `prefix`
    /// and removes it on drop (parallel tests never see each other's).
    struct TailFaultGuard(PathBuf);

    impl TailFaultGuard {
        fn install(prefix: &Path) -> Self {
            METADATA_TAIL_FAULT_PREFIXES
                .lock()
                .unwrap()
                .push(prefix.to_path_buf());
            Self(prefix.to_path_buf())
        }
    }

    impl Drop for TailFaultGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = METADATA_TAIL_FAULT_PREFIXES.lock() {
                g.retain(|p| p != &self.0);
            }
        }
    }

    /// The streamed receive (push, pull, remote-to-remote). Before
    /// cr-win-1 a failed tail left the written bytes in place — the
    /// source's size, stamped at the write time — which every compare,
    /// a retry pass's included, took for a finished copy.
    #[tokio::test]
    async fn a_streamed_record_whose_metadata_tail_fails_leaves_no_target() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("tail.bin"), b"older version").unwrap();
        let _fault = TailFaultGuard::install(&dst);
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());
        let mut reader: &[u8] = b"payloadNEXT-RECORD";
        let outcome = sink
            .write_file_stream(&make_file_header("tail.bin", 7), &mut reader)
            .await
            .expect("a failed tail is one file's failure");
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0]
                .reason
                .contains("injected metadata-tail fault"),
            "{:?}",
            outcome.failures
        );
        assert!(
            !dst.join("tail.bin").exists(),
            "no same-size copy may stay behind looking finished"
        );
        assert!(
            outcome.removed_incomplete().contains("tail.bin".as_bytes()),
            "cr-rework-3: the removal is reported"
        );
    }

    /// A tar-shard member (small files) whose tail fails is removed; its
    /// siblings land.
    #[tokio::test]
    async fn a_shard_member_whose_metadata_tail_fails_leaves_no_target() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        for (name, content) in [("a.txt", &b"alpha"[..]), ("sub/b.txt", &b"bravo"[..])] {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, content).unwrap();
        }
        let _fault = TailFaultGuard::install(&dst.join("sub"));
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig::default(),
        );
        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers: vec![
                    make_file_header("a.txt", 5),
                    make_file_header("sub/b.txt", 5),
                ],
                data: builder.into_inner().unwrap(),
                skipped: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_written, 1, "{outcome:?}");
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"alpha");
        assert!(
            !dst.join("sub/b.txt").exists(),
            "the failed member may not stay behind looking finished"
        );
        assert!(
            outcome
                .removed_incomplete()
                .contains("sub/b.txt".as_bytes()),
            "cr-rework-3: the removal is reported"
        );
        assert!(!outcome.removed_incomplete().contains("a.txt".as_bytes()));
    }

    /// The local route's plain copy: the guard already removed a partial
    /// on a mid-copy error (cr-ssc4-2); a failed tail is settled the same
    /// way.
    #[tokio::test]
    async fn a_local_copy_whose_metadata_tail_fails_leaves_no_target() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), b"new content").unwrap();
        std::fs::write(dst.join("a.bin"), b"stale").unwrap();
        let _fault = TailFaultGuard::install(&dst);
        let outcome = local_sink(&src, &dst)
            .write_payload(PreparedPayload::File(make_file_header("a.bin", 11)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(!dst.join("a.bin").exists());
        assert!(
            outcome.removed_incomplete().contains("a.bin".as_bytes()),
            "cr-rework-3: the removal is reported"
        );
    }

    /// cr-rework-3: a record the source closed failed after its bytes
    /// started landing is removed, and the removal is reported.
    #[tokio::test]
    async fn an_aborted_record_reports_its_removed_target() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());
        let mut record = sink
            .begin_record(&make_file_header("half.bin", 10))
            .await
            .unwrap();
        record.write(b"12345").await.unwrap();
        let outcome = record.abort("source: read error: injected").await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(!dst.join("half.bin").exists());
        assert!(outcome.removed_incomplete().contains("half.bin".as_bytes()));
        assert!(outcome.failures[0].reason.starts_with("source: read error"));
    }

    /// A sink that claims for its run, and those claims.
    #[cfg(unix)]
    fn sink_with_claims(
        src: &Path,
        dst: &Path,
    ) -> (FsTransferSink, Arc<crate::claims::DestinationClaims>) {
        let claims = Arc::new(crate::claims::DestinationClaims::new());
        let sink = FsTransferSink::new(
            src.to_path_buf(),
            dst.to_path_buf(),
            FsSinkConfig {
                claims: Some(Arc::clone(&claims)),
                ..FsSinkConfig::default()
            },
        );
        (sink, claims)
    }

    /// ci-claim-outlives-file: a record the source retracted, written in place
    /// over the file that stood at its name, removes that file — and its claim
    /// on it ends with it. Kept, the run held a number the system had given
    /// back: ext4 and XFS give it to the next file made, and that file, another
    /// entry's, failed as "the same file as" this one, never retried, an empty
    /// file left at its name (CI's Linux runner, 2026-11-29: `sub/ok2.bin`
    /// after a retracted `locked.bin`). Asked here as that next file's writer
    /// asks, which a filesystem that never gives a number back cannot show.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retracted_record_gives_its_files_number_back_with_the_file() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("locked.bin"), b"stale").unwrap();
        let stood = std::fs::metadata(dst.join("locked.bin")).unwrap();
        let number = (stood.dev(), stood.ino());
        let (sink, claims) = sink_with_claims(&tmp.path().join("src"), &dst);
        let mut record = sink
            .begin_record(&make_file_header("locked.bin", 10))
            .await
            .unwrap();
        record.write(b"12345").await.unwrap();
        let outcome = record.abort("source: read error: injected").await.unwrap();
        assert!(
            outcome
                .removed_incomplete()
                .contains("locked.bin".as_bytes()),
            "{outcome:?}"
        );
        assert!(!dst.join("locked.bin").exists());
        let next = EntryName::of("sub/ok2.bin", None);
        assert_eq!(
            claims.claim(Some(number), &next),
            Ok(()),
            "the next file given the removed file's number is its own name's"
        );
    }

    /// ci-claim-outlives-file: the same for a local copy whose metadata tail
    /// failed — written in place over the file at its name, then removed (CI's
    /// Linux runner, 2026-11-29: 26 of 70 such files failed so).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_copy_removed_after_its_tail_failed_gives_its_files_number_back() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), b"new content").unwrap();
        std::fs::write(dst.join("a.bin"), b"stale").unwrap();
        let stood = std::fs::metadata(dst.join("a.bin")).unwrap();
        let number = (stood.dev(), stood.ino());
        let _fault = TailFaultGuard::install(&dst);
        let (sink, claims) = sink_with_claims(&src, &dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("a.bin", 11)))
            .await
            .unwrap();
        assert!(
            outcome.removed_incomplete().contains("a.bin".as_bytes()),
            "{outcome:?}"
        );
        assert!(!dst.join("a.bin").exists());
        let next = EntryName::of("b.bin", None);
        assert_eq!(
            claims.claim(Some(number), &next),
            Ok(()),
            "the next file given the removed file's number is its own name's"
        );
    }

    /// The local route's resume copy keeps its partial for the next run,
    /// one byte longer than the source so no compare can match it. A file
    /// that did not exist before says so in its reason, which is how the
    /// CLI's retry pass knows to re-send it under `--ignore-existing`.
    #[tokio::test]
    async fn a_local_resume_whose_metadata_tail_fails_keeps_an_unfinished_partial() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("old.bin"), b"0123456789").unwrap();
        std::fs::write(src.join("new.bin"), b"0123456789").unwrap();
        std::fs::write(dst.join("old.bin"), b"abcdefghij").unwrap();
        let _fault = TailFaultGuard::install(&dst);
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        for (name, created) in [("old.bin", false), ("new.bin", true)] {
            let outcome = sink
                .write_payload(PreparedPayload::File(make_file_header(name, 10)))
                .await
                .unwrap();
            assert_eq!(outcome.files_failed_total, 1, "{name}: {outcome:?}");
            assert_eq!(
                std::fs::metadata(dst.join(name)).unwrap().len(),
                11,
                "{name}: the partial stays, one byte longer than the source"
            );
            assert_eq!(
                outcome.failures[0]
                    .reason
                    .contains(INCOMPLETE_LEFT_IN_PLACE),
                created,
                "{name}: {:?}",
                outcome.failures
            );
        }
    }

    /// cr-ecm19-1: a local resume that cannot have its partial — a file
    /// this run may write but not read, in a folder closed to removals —
    /// leaves it exactly as it stands. Its cleanup was armed first and
    /// marked the name: the file was cut to one byte longer than the
    /// source. And one that has it marks THAT file when it fails, through
    /// its handle: another file moved over the name since is untouched.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_resume_settles_only_the_partial_it_has() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Opened(PathBuf);
        impl Drop for Opened {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| !prefix.starts_with(&self.0));
                }
            }
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let _opened = Opened(dst.clone());
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(dst.join("probe"), b"").is_ok() {
            eprintln!("skipped: this process is not barred by a directory's mode");
            return;
        }
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(src.join("kept.bin"), b"new").unwrap();
        let before = b"prev and twenty-five more by".to_vec();
        std::fs::write(dst.join("kept.bin"), &before).unwrap();
        std::fs::set_permissions(dst.join("kept.bin"), std::fs::Permissions::from_mode(0o200))
            .unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("kept.bin", 3)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dst.join("kept.bin"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_eq!(
            std::fs::read(dst.join("kept.bin")).unwrap(),
            before,
            "left as it stood"
        );

        // Had, then another file moved over the name, then a failure.
        std::fs::write(src.join("moved.bin"), b"0123456789").unwrap();
        std::fs::write(dst.join("moved.bin"), b"abcdefghij").unwrap();
        std::fs::set_permissions(
            dst.join("moved.bin"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's").unwrap();
        let at = dst.join("moved.bin");
        AFTER_CLAIM_HOOKS.lock().unwrap().push((
            at.clone(),
            // Once: the seam is passed again once the blocks are written.
            Arc::new(move |name: &Path| {
                let _ = std::fs::rename(&theirs, name);
            }),
        ));
        let _fault = TailFaultGuard::install(&dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("moved.bin", 10)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&at).unwrap(), b"somebody's", "untouched");
    }

    /// cr-ecm21-4: a failed wire resume marks the partial its hold holds,
    /// through that — never whatever stands at the name: a file of the
    /// source's size renamed there since was looked at, opened again by the
    /// name, and marked one byte longer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_wire_resume_marks_only_the_partial_it_holds() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("r.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("r.bin".to_string()),
            offset: 0,
            bytes: b"AB".to_vec(),
        })
        .await
        .unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's").unwrap();
        std::fs::rename(&theirs, &at).unwrap();
        sink.hold_resume_block_failure(
            &EntryName::from("r.bin"),
            &eyre::eyre!("a block that failed"),
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&at).unwrap(), b"somebody's", "not marked");
    }

    /// TRANSFER_RULINGS T3, a resume's flush, on the wire: a record that
    /// wrote blocks flushes its file to disk before it is cut to its length
    /// (and so before it is stamped); one that wrote nothing — every block
    /// matched — makes no flush.
    #[tokio::test]
    async fn a_wire_resume_is_flushed_before_its_length_only_where_it_wrote() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let complete = |name: &str| PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from(name.to_string()),
            total_size: 10,
            mtime_seconds: 1_600_000_000,
            permissions: 0o100600,
            windows_metadata: None,
        };
        // Written: one block, then the completion.
        let written = dst.join("written.bin");
        std::fs::write(&written, b"0123456789").unwrap();
        sink.note_resume_baseline(&EntryName::from("written.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("written.bin"), 10)
            .await
            .unwrap();
        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("written.bin".to_string()),
            offset: 0,
            bytes: b"abcdefghij".to_vec(),
        })
        .await
        .unwrap();
        let outcome = sink.write_payload(complete("written.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(&written).unwrap(), b"abcdefghij");
        assert_eq!(
            crate::copy::finish_steps_of(&written),
            ["flush", "length"],
            "flushed before it is cut to its length"
        );
        // Nothing written: every block matched, the completion alone.
        let matched = dst.join("matched.bin");
        std::fs::write(&matched, b"0123456789").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&matched, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        sink.note_resume_baseline(
            &EntryName::from("matched.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(
                &std::fs::metadata(&matched).unwrap(),
            )),
        );
        let outcome = sink.write_payload(complete("matched.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(&matched).unwrap(), b"0123456789");
        assert_eq!(
            crate::copy::finish_steps_of(&matched),
            ["length"],
            "nothing written, nothing flushed"
        );
    }

    /// cr-ecm26-6: the sink's own skip — as the public receive pipeline calls
    /// it — leaves nothing noted for the file. Left to the session's
    /// wrappers, it kept the baseline.
    #[tokio::test]
    async fn the_sinks_own_skip_leaves_nothing_noted() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        let outcome = sink
            .skip_record(&EntryName::from("r.bin"), "source: cannot open")
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(sink.baselines_noted(), 0, "its baseline gone");
    }

    /// cr-ecm27-3: a link that takes the name of a wire resume's whole hold
    /// before it is looked at is left as it is, and the file fails.
    /// Replaced, the link was overwritten.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_that_takes_the_name_of_a_whole_hold_is_left() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        let elsewhere = dst.join("elsewhere");
        std::fs::write(&elsewhere, b"elsewhere").unwrap();
        {
            let (at, to) = (at.clone(), elsewhere.clone());
            crate::copy::AFTER_A_RESOLVE_HOOKS.lock().unwrap().push((
                at.clone(),
                Arc::new(move |_: &Path| {
                    std::fs::remove_file(&at).unwrap();
                    std::os::unix::fs::symlink(&to, &at).unwrap();
                }),
            ));
        }
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        crate::copy::AFTER_A_RESOLVE_HOOKS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        held.unwrap();
        assert!(
            std::fs::symlink_metadata(&at)
                .unwrap()
                .file_type()
                .is_symlink(),
            "left a link"
        );
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"elsewhere");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
    }

    /// cr-ecm28-1: a FIFO put in a hashed file's place before its hold does
    /// not hold the hold: it is opened without waiting, found no regular
    /// file, and the file fails. Opened to be read, it waited for a writer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_put_in_a_hashed_files_place_does_not_hold_the_hold() {
        use std::os::unix::fs::FileTypeExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("r.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        std::fs::remove_file(&at).unwrap();
        let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let held = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            sink.hold_resume_partial(&EntryName::from("r.bin"), 10),
        )
        .await;
        let Ok(held) = held else {
            // A writer lets the waiting open go, so the test can end.
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the hold waited on the FIFO");
        };
        held.unwrap();
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert!(std::fs::symlink_metadata(&at)
            .unwrap()
            .file_type()
            .is_fifo());
    }

    /// cr-ecm28-4: a wire resume's hashed hold that cannot mark its partial
    /// unfinished (`EFBIG`) gets the partial's mode back, its bytes kept, and
    /// the file fails. Marked after the rollback was let go, a 0644 file was
    /// left 0600.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hashed_hold_that_cannot_mark_its_partial_gets_the_mode_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"01234567").unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("r.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        MARK_FAULTS.lock().unwrap().push(at.clone());
        let held = sink.hold_resume_partial(&EntryName::from("r.bin"), 8).await;
        MARK_FAULTS.lock().unwrap().retain(|fault| fault != &at);
        held.unwrap();
        assert_eq!(
            std::fs::metadata(&at).unwrap().permissions().mode() & 0o777,
            0o644,
            "its mode as it was"
        );
        assert_eq!(std::fs::read(&at).unwrap(), b"01234567", "its bytes kept");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 8,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
    }

    /// cr-ecm27-4: a wire resume's hashed hold whose writable reopen is
    /// refused gets the partial's mode back: it stands as it did, and the
    /// file fails. Left made private, a 0644 file became 0600.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hashed_hold_refused_its_reopen_gets_the_mode_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("r.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        HASHED_REOPEN_FAULTS.lock().unwrap().push(at.clone());
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        HASHED_REOPEN_FAULTS
            .lock()
            .unwrap()
            .retain(|fault| fault != &at);
        held.unwrap();
        assert_eq!(
            std::fs::metadata(&at).unwrap().permissions().mode() & 0o777,
            0o644,
            "its mode as it was"
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
    }

    /// cr-ecm25-6: a file the source skips leaves nothing noted for it: its
    /// baseline and raw name go. Settled in the ledger alone, the baseline
    /// stayed to the session's end.
    #[tokio::test]
    async fn a_skipped_record_leaves_nothing_noted_for_it() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        assert_eq!(sink.baselines_noted(), 1);
        sink.forget_resume(&EntryName::from("r.bin"));
        assert_eq!(sink.baselines_noted(), 0, "its baseline gone");
    }

    /// cr-ecm24-8: a resume record that closes — failed by its source, or
    /// completed — leaves nothing noted for it: its hold's
    /// mark goes with its handle and baseline. They stayed to the session's
    /// end.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_record_leaves_nothing_noted_for_it() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        for (name, failed) in [("failed.bin", true), ("done.bin", false)] {
            let at = dst.join(name);
            std::fs::write(&at, b"0123456789").unwrap();
            sink.note_resume_baseline(
                &EntryName::from(name),
                ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
            );
            sink.hold_resume_partial(&EntryName::from(name), 10)
                .await
                .unwrap();
            if failed {
                sink.fail_resume_record(&EntryName::from(name), "source: read error")
                    .await
                    .unwrap();
            } else {
                let outcome = sink
                    .write_payload(PreparedPayload::FileBlockComplete {
                        name: crate::entry_name::EntryName::from(name.to_string()),
                        total_size: 10,
                        mtime_seconds: 0,
                        permissions: 0o600,
                        windows_metadata: None,
                    })
                    .await
                    .unwrap();
                assert!(!outcome.file_failed(name), "{outcome:?}");
            }
        }
        assert_eq!(sink.records_noted(), 0, "nothing noted");
    }

    /// cr-ecm24-5: a hold with no word of the hashes that cannot make its
    /// partial private fails the file: nothing is written to it, its mode is
    /// as it was. The refusal was logged, and the file patched and reported
    /// written with the mode it had.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hold_that_cannot_make_its_partial_private_fails_the_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        PRIVATE_FAULTS.lock().unwrap().push(at.clone());
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        PRIVATE_FAULTS.lock().unwrap().retain(|fault| fault != &at);
        held.unwrap();
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(outcome.files_written, 0, "{outcome:?}");
    }

    /// cr-ecm24-1: a wire hold with no word of the hashes, through a link to a
    /// name outside the destination not there yet, makes nothing there: the
    /// file fails. Opened by its name to be made, the link was followed out.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hold_with_no_word_of_the_hashes_makes_nothing_outside() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        std::os::unix::fs::symlink("../outside/new", dst.join("r.bin")).unwrap();
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing made outside"
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    /// cr-ecm24-3: a wire resume into a destination that is one file — a pull
    /// to an exact file path — holds a fresh partial in that file's place
    /// and completes. Its directory, above the destination, was judged
    /// outside it and the file failed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resume_into_a_destination_that_is_one_file_completes() {
        let tmp = tempdir().unwrap();
        let at = tmp.path().join("one.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            at.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from(""), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from(""), 10)
            .await
            .unwrap();
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from(String::new()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(!outcome.file_failed(""), "{outcome:?}");
        assert_eq!(std::fs::metadata(&at).unwrap().len(), 10);
    }

    /// cr-ecm23-3: a link at the destination whose chain ends outside it —
    /// at a name not there yet — is not followed out: the file fails, and
    /// nothing is made outside. The check by path passed it (what it names
    /// does not exist, so its directory was judged), and the fresh partial
    /// was made where the chain ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_partial_is_not_made_outside_the_destination() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        std::os::unix::fs::symlink("../outside/new", dst.join("r.bin")).unwrap();
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing made outside"
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    /// cr-ecm23-2: a hold with no word of the hashes whose first look at the
    /// file fails fails the file: its completion is refused. The failure was
    /// passed over, and the completion, holding nothing, opened the name and
    /// reported the file written.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hold_with_no_word_of_the_hashes_fails_when_it_cannot_be_had() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        IDENTITY_FAULTS.lock().unwrap().push(at.clone());
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        IDENTITY_FAULTS.lock().unwrap().retain(|fault| fault != &at);
        held.unwrap();
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(outcome.files_written, 0, "{outcome:?}");
    }

    /// cr-ecm25-2: where nothing stands, a wire resume's partial is made in
    /// the directory held and ready before it takes the name — a look that
    /// fails leaves nothing there — and it takes the name only while nothing
    /// does: what comes to stand there first is left as it is. Made by the
    /// name, a nine-byte file was left where the look failed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_partial_where_nothing_stands_is_ready_before_it_takes_the_name() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("gone.bin");
        sink.note_resume_baseline(&EntryName::from("gone.bin"), ResumeBaseline::Whole);
        IDENTITY_FAULTS.lock().unwrap().push(at.clone());
        let held = sink
            .hold_resume_partial(&EntryName::from("gone.bin"), 8)
            .await;
        IDENTITY_FAULTS.lock().unwrap().retain(|fault| fault != &at);
        held.unwrap();
        assert_eq!(
            std::fs::read_dir(&dst).unwrap().count(),
            0,
            "nothing left where the look failed"
        );

        let late = dst.join("late.bin");
        {
            let late = late.clone();
            crate::copy::BEFORE_A_FRESH_PARTIAL_IS_MADE_HOOKS
                .lock()
                .unwrap()
                .push((
                    late.clone(),
                    Arc::new(move |_: &Path| std::fs::write(&late, b"theirs").unwrap()),
                ));
        }
        sink.note_resume_baseline(&EntryName::from("late.bin"), ResumeBaseline::Whole);
        let held = sink
            .hold_resume_partial(&EntryName::from("late.bin"), 8)
            .await;
        crate::copy::BEFORE_A_FRESH_PARTIAL_IS_MADE_HOOKS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &late);
        held.unwrap();
        assert_eq!(std::fs::read(&late).unwrap(), b"theirs", "left as it is");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("late.bin".to_string()),
                total_size: 8,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("late.bin"), "{outcome:?}");
        assert_eq!(std::fs::read(&late).unwrap(), b"theirs");
    }

    /// cr-ecm32-5: a fresh partial a local resume leaves behind — marked
    /// unfinished, its first look refused — is reported as this run's
    /// incomplete copy left in place, in the words the summary's
    /// left-in-place set is read from. Named only in the error, it was
    /// missing from that set, and from what retries and job records read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_partial_left_behind_is_reported_left_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("r.bin"), b"8 bytes!").unwrap();
        std::fs::set_permissions(src.join("r.bin"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let at = dst.join("r.bin");
        // Wider than its source: not reused, a fresh partial is made for it.
        std::fs::write(&at, b"half").unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        crate::copy::FRESH_LOOK_FAULTS
            .lock()
            .unwrap()
            .push(at.clone());
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("r.bin", 8)))
            .await
            .unwrap();
        crate::copy::FRESH_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &at);
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0]
                .reason
                .contains(INCOMPLETE_LEFT_IN_PLACE),
            "{}",
            outcome.failures[0].reason
        );
        assert!(outcome.failures[0].left_in_place, "said by its flag");
        assert!(outcome.left_in_place_holds("r.bin"));
        assert_eq!(
            std::fs::metadata(&at).unwrap().len(),
            9,
            "marked unfinished"
        );
    }

    /// cr-ecm32-3: a local copy whose source is a FIFO — put in a file's
    /// place after the scan, no one writing it — does not wait on it: the
    /// file fails. Opened as any file is, it waited for a writer, and the
    /// copy with it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_a_local_source_does_not_hold_the_copy() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let at = src.join("pipe.bin");
        let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let (src, dst) = (src.clone(), dst.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let failed = runtime.block_on(async {
                    let sink = FsTransferSink::new(src, dst, FsSinkConfig::default());
                    sink.write_payload(PreparedPayload::File(make_file_header("pipe.bin", 0)))
                        .await
                        .map(|outcome| outcome.files_failed_total)
                });
                let _ = done.send(failed.map_err(|error| format!("{error:#}")));
            });
        }
        let Ok(failed) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the copy waited on the FIFO");
        };
        assert_eq!(failed, Ok(1), "the file fails");
    }

    /// cr-ecm33-2: a local copy that fails after giving its file a read-only
    /// source's mode, in a directory it cannot remove from, marks the file
    /// unfinished through the handle it wrote through — one byte longer than
    /// its source — and says it was left. Opened again by name, the file
    /// could not be written, and was left at its source's size.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn a_local_copy_marks_what_it_cannot_remove_through_its_handle() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Reopened(PathBuf);
        impl Drop for Reopened {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                if let Ok(mut prefixes) = METADATA_TAIL_FAULT_PREFIXES.lock() {
                    prefixes.retain(|prefix| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("ro.bin"), b"8 bytes!").unwrap();
        std::fs::set_permissions(src.join("ro.bin"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        std::fs::write(dst.join("ro.bin"), b"old").unwrap();
        let _reopened = Reopened(dst.clone());
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(dst.join("probe"), b"").is_ok() {
            eprintln!("SKIPPED: this process is not barred by a directory's mode");
            return;
        }
        METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst.clone());
        let sink = FsTransferSink::new(src.clone(), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("ro.bin", 8)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0]
                .reason
                .contains(INCOMPLETE_LEFT_IN_PLACE),
            "{}",
            outcome.failures[0].reason
        );
        assert!(outcome.failures[0].left_in_place, "said by its flag");
        assert_eq!(
            std::fs::metadata(dst.join("ro.bin")).unwrap().len(),
            9,
            "marked unfinished, not at its source's size"
        );
    }

    /// cr-ecm34-2: the same for a copy that keeps what exists
    /// (`--ignore-existing`): what it made, given its read-only source's
    /// mode, in a directory barred once it was made, is marked unfinished
    /// through the handle it wrote through — one byte longer than its source
    /// — and said to be left. Held by the copy only, the file could not be
    /// opened again to be marked, and was left at its source's size, which a
    /// retry comparing sizes skips.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn an_exclusive_copy_marks_what_it_cannot_remove_through_its_handle() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Reopened(PathBuf);
        impl Drop for Reopened {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                if let Ok(mut prefixes) = METADATA_TAIL_FAULT_PREFIXES.lock() {
                    prefixes.retain(|prefix| prefix != &self.0);
                }
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("ro.bin"), b"8 bytes!").unwrap();
        std::fs::set_permissions(src.join("ro.bin"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        let _reopened = Reopened(dst.clone());
        // Probe: is this process barred by a directory's mode at all?
        let probe_dir = tmp.path().join("probe");
        std::fs::create_dir_all(&probe_dir).unwrap();
        std::fs::set_permissions(&probe_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let barred = std::fs::write(probe_dir.join("probe"), b"").is_err();
        std::fs::set_permissions(&probe_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !barred {
            eprintln!("SKIPPED: this process is not barred by a directory's mode");
            return;
        }
        let barred_dir = dst.clone();
        AFTER_CLAIM_HOOKS.lock().unwrap().push((
            dst.clone(),
            Arc::new(move |_: &Path| {
                let _ =
                    std::fs::set_permissions(&barred_dir, std::fs::Permissions::from_mode(0o555));
            }),
        ));
        METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst.clone());
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                ignore_existing: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("ro.bin", 8)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0].left_in_place,
            "said by its flag: {outcome:?}"
        );
        assert_eq!(
            std::fs::metadata(dst.join("ro.bin")).unwrap().len(),
            9,
            "marked unfinished, not at its source's size"
        );
    }

    /// TRANSFER_RULINGS T2 (a later retry): the writers' second look. A
    /// retry's diff found an entry's place empty: its writer makes the name
    /// only by a creation that fails if it is taken — a local copy, a
    /// streamed record and a tar member alike — and what came there since is
    /// left as it is, the entry failed in the refusal's own words. The diff
    /// found the entry's own file there: its writer writes only while that
    /// file is what it opens — another put in its place is left as it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retrys_writers_write_only_what_is_shown_the_entrys_own() {
        use crate::claims::{Claimer, DestinationClaims, EntryName, PlaceRule};
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        for name in [
            "copied.bin",
            "streamed.bin",
            "member.bin",
            "own.bin",
            "swapped.bin",
        ] {
            std::fs::write(src.join(name), b"from the source").unwrap();
            std::fs::write(dst.join(name), b"came there").unwrap();
        }
        let claims = Arc::new(DestinationClaims::new());
        for name in ["copied.bin", "streamed.bin", "member.bin"] {
            claims.set_rule(&EntryName::of(name, None), PlaceRule::Make);
        }
        let identity = |name: &str| {
            crate::claims::identity_of(&std::fs::metadata(dst.join(name)).unwrap()).unwrap()
        };
        claims.set_rule(
            &EntryName::of("own.bin", None),
            PlaceRule::File(identity("own.bin")),
        );
        claims.set_rule(
            &EntryName::of("swapped.bin", None),
            PlaceRule::File(identity("own.bin")),
        );
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                claims: Some(Arc::clone(&claims)),
                ..FsSinkConfig::default()
            },
        );
        let refused = |outcome: &SinkOutcome, name: &str| {
            assert_eq!(outcome.files_failed_total, 1, "{name}: {outcome:?}");
            assert!(
                outcome.failures[0]
                    .reason
                    .contains("a retry does not write over it"),
                "{name}: {outcome:?}"
            );
            assert_eq!(
                std::fs::read(dst.join(name)).unwrap(),
                b"came there",
                "{name}: left as it is"
            );
        };
        let copied = sink
            .write_payload(PreparedPayload::File(make_file_header("copied.bin", 15)))
            .await
            .unwrap();
        refused(&copied, "copied.bin");
        let mut body: &[u8] = b"from the source";
        let streamed = sink
            .write_file_stream(&make_file_header("streamed.bin", 15), &mut body)
            .await
            .unwrap();
        refused(&streamed, "streamed.bin");
        let member = crate::remote::transfer::tar_safety::ExtractedFile {
            rel: "member.bin".to_string(),
            dest_path: dst.join("member.bin"),
            raw: None,
            contents: b"from the source".to_vec(),
            mtime: None,
            permissions: None,
            size: 15,
            windows_metadata: None,
        };
        let written = write_shard_member(
            &member,
            false,
            false,
            None,
            &Claimer::new(Some(&claims), "member.bin", None),
        );
        let Err(failed) = written else {
            panic!("the member is written over what came there");
        };
        assert!(
            format!("{:#}", failed.error).contains("a retry does not write over it"),
            "{:#}",
            failed.error
        );
        assert_eq!(
            std::fs::read(dst.join("member.bin")).unwrap(),
            b"came there"
        );

        let swapped = sink
            .write_payload(PreparedPayload::File(make_file_header("swapped.bin", 15)))
            .await
            .unwrap();
        refused(&swapped, "swapped.bin");
        let own = sink
            .write_payload(PreparedPayload::File(make_file_header("own.bin", 15)))
            .await
            .unwrap();
        assert_eq!(own.files_failed_total, 0, "{own:?}");
        assert_eq!(
            std::fs::read(dst.join("own.bin")).unwrap(),
            b"from the source"
        );
    }

    /// cr-ecm36-1: a streamed record and a tar member make their files with
    /// the destination's root: a link at the name that leads out of the
    /// destination, to nothing, makes nothing outside — the file fails.
    /// Made with no root, the file was made where the link led.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_receivers_make_nothing_outside_the_destination() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        for dir in [&src, &dst, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink("../outside/streamed.bin", dst.join("streamed.bin")).unwrap();
        std::os::unix::fs::symlink("../outside/member.bin", dst.join("member.bin")).unwrap();
        let sink = FsTransferSink::new(src.clone(), dst.clone(), FsSinkConfig::default());
        let mut body: &[u8] = b"news";
        let outcome = sink
            .write_file_stream(&make_file_header("streamed.bin", 4), &mut body)
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            !outside.join("streamed.bin").exists(),
            "nothing made outside"
        );

        let root = std::fs::canonicalize(&dst).unwrap();
        let member = crate::remote::transfer::tar_safety::ExtractedFile {
            rel: "member.bin".to_string(),
            dest_path: dst.join("member.bin"),
            raw: None,
            contents: b"new".to_vec(),
            mtime: None,
            permissions: None,
            size: 3,
            windows_metadata: None,
        };
        assert!(write_shard_member(
            &member,
            false,
            false,
            Some(&crate::copy::Within::hold(&root)),
            &crate::claims::Claimer::none()
        )
        .is_err());
        assert!(!outside.join("member.bin").exists(), "nothing made outside");
    }

    /// cr-ecm37-1 (Linux): a tar member whose directory on the way leads out
    /// of the destination has nothing made outside — no file, and none of
    /// the directories it would need. By the name, they were made there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_under_a_directory_that_leads_out_makes_nothing_outside() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink("../outside", dst.join("sub")).unwrap();
        let root = std::fs::canonicalize(&dst).unwrap();
        let member = crate::remote::transfer::tar_safety::ExtractedFile {
            rel: "sub/x/member.bin".to_string(),
            dest_path: dst.join("sub").join("x").join("member.bin"),
            raw: None,
            contents: b"new".to_vec(),
            mtime: None,
            permissions: None,
            size: 3,
            windows_metadata: None,
        };
        let within = crate::copy::Within::hold(&root).named(dst.clone(), PathBuf::new());
        assert!(write_shard_member(
            &member,
            false,
            false,
            Some(&within),
            &crate::claims::Claimer::none()
        )
        .is_err());
        assert!(!outside.join("x").exists(), "nothing made outside");
    }

    /// cr-ecm33-1: an ordinary local copy through a link standing at its
    /// destination — to a file in the destination — lands in the file the
    /// link names, keeps the link, and is delivered. Its completion asked
    /// the name itself, found the link, and refused the copy as if the name
    /// were taken (`--ignore-existing`'s words, the option off).
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn an_ordinary_copy_through_a_destination_link_is_delivered() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("link.bin"), b"new bytes").unwrap();
        std::fs::write(dst.join("real.bin"), b"old").unwrap();
        std::os::unix::fs::symlink("real.bin", dst.join("link.bin")).unwrap();
        let sink = FsTransferSink::new(src.clone(), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("link.bin", 9)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert!(dst.join("link.bin").is_symlink(), "the link kept");
        assert_eq!(std::fs::read(dst.join("real.bin")).unwrap(), b"new bytes");
    }

    /// cr-ecm32-2: a local copy's cleanup is armed for the file it opened
    /// and no other: one put at the name in its place before the copy
    /// fails is left as it is. Armed for the name after a probe, the
    /// cleanup removed whatever stood there by then.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn a_local_copys_cleanup_removes_only_the_file_it_opened() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("new.bin"), b"new").unwrap();
        let at = dst.join("new.bin");
        {
            let (at, aside) = (at.clone(), tmp.path().join("theirs"));
            crate::remote::transfer::sink::AFTER_COPY_FAULT_HOOKS
                .lock()
                .unwrap()
                .push((
                    at.clone(),
                    std::sync::Arc::new(move |_: &Path| {
                        std::fs::write(&aside, b"theirs").unwrap();
                        std::fs::rename(&aside, &at).unwrap();
                        Err(std::io::Error::other("a read that failed"))
                    }),
                ));
        }
        let sink = FsTransferSink::new(src.clone(), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("new.bin", 3)))
            .await
            .unwrap();
        crate::remote::transfer::sink::AFTER_COPY_FAULT_HOOKS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&at).unwrap(), b"theirs", "left as it is");
    }

    /// cr-ecm31-4: a local copy over a FIFO at its destination, no one
    /// reading it, does not wait on it: the probe refuses it at once, the
    /// file fails, and the FIFO is left as it is. And where a copy, or a
    /// streamed record, makes its file, a FIFO there is refused too. Opened
    /// to be written, each waited for a reader, and the transfer with it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_a_destination_does_not_hold_the_copy() {
        use std::os::unix::fs::FileTypeExt as _;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let fifo = |at: &Path| {
            let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        };
        std::fs::write(src.join("kept.bin"), b"new").unwrap();
        let kept = dst.join("kept.bin");
        fifo(&kept);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let (src, dst) = (src.clone(), dst.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let failed = runtime.block_on(async {
                    let sink = FsTransferSink::new(src, dst, FsSinkConfig::default());
                    sink.write_payload(PreparedPayload::File(make_file_header("kept.bin", 3)))
                        .await
                        .map(|outcome| outcome.files_failed_total)
                });
                let _ = done.send(failed.map_err(|error| format!("{error:#}")));
            });
        }
        let Ok(failed) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            // A reader lets the waiting open go, so the test can end.
            let _ = std::fs::File::open(&kept);
            panic!("the copy waited on the FIFO");
        };
        assert_eq!(failed, Ok(1), "the file fails");
        assert!(
            std::fs::symlink_metadata(&kept)
                .unwrap()
                .file_type()
                .is_fifo(),
            "left as it is"
        );

        let made = dst.join("made.bin");
        fifo(&made);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let made = made.clone();
            std::thread::spawn(move || {
                let _ = done.send((
                    create_to_write(&made, false, false, None, &crate::claims::Claimer::none())
                        .is_err(),
                    crate::copy::create_regular(&made).is_err(),
                ));
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            let _ = std::fs::File::open(&made);
            panic!("making the file waited on the FIFO");
        };
        assert_eq!(refused, (true, true), "a FIFO is no file to copy into");
    }

    /// cr-ecm32-1: a whole-file resume writes only where its comparison led:
    /// one the comparison could not justify fails its file at the hold, and
    /// makes nothing; and one whose chain of links was redirected since —
    /// between two empty names — makes nothing at the new one, and fails.
    /// Looked at by the hold alone, the first replaced whatever had come;
    /// the second made its partial where the redirected link pointed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_whole_resume_writes_only_where_its_comparison_led() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let complete = |name: &str| PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from(name.to_string()),
            total_size: 10,
            mtime_seconds: 0,
            permissions: 0o600,
            windows_metadata: None,
        };
        let late = dst.join("late.bin");
        std::fs::write(&late, b"theirs").unwrap();
        sink.note_resume_baseline(&EntryName::from("late.bin"), ResumeBaseline::Unjustified);
        sink.hold_resume_partial(&EntryName::from("late.bin"), 10)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&late).unwrap(), b"theirs", "left as it is");
        let outcome = sink.write_payload(complete("late.bin")).await.unwrap();
        assert!(outcome.file_failed("late.bin"), "{outcome:?}");

        let link = dst.join("link.bin");
        std::os::unix::fs::symlink("mid.bin", &link).unwrap();
        std::os::unix::fs::symlink("a.bin", dst.join("mid.bin")).unwrap();
        let place = crate::copy::resolve_destination(&link, None)
            .unwrap()
            .place()
            .unwrap();
        let leaf = crate::moved::Version::of(&std::fs::symlink_metadata(&link).unwrap());
        sink.note_resume_baseline(
            &EntryName::from("link.bin"),
            ResumeBaseline::WholeOf {
                leaf: Some(leaf),
                end: None,
                place: Some(place),
            },
        );
        std::fs::remove_file(dst.join("mid.bin")).unwrap();
        std::os::unix::fs::symlink("b.bin", dst.join("mid.bin")).unwrap();
        sink.hold_resume_partial(&EntryName::from("link.bin"), 10)
            .await
            .unwrap();
        assert!(!dst.join("b.bin").exists(), "nothing made at the new name");
        assert!(!dst.join("a.bin").exists());
        let outcome = sink.write_payload(complete("link.bin")).await.unwrap();
        assert!(outcome.file_failed("link.bin"), "{outcome:?}");
    }

    /// cr-ecm31-2: a wire resume sent whole where nothing was found leaves a
    /// link come to the name since — one to nothing, in the destination —
    /// as it is, and makes nothing where it points; and one whose file has
    /// simply gone since makes its partial at the empty name. Followed, the
    /// link's empty end passed for the empty name and the partial was made
    /// at another name; gone, the file was taken for a conflict.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_wires_whole_resume_tells_an_empty_name_from_a_link_to_nothing() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let linked = dst.join("linked.bin");
        std::os::unix::fs::symlink("elsewhere.bin", &linked).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("linked.bin"),
            ResumeBaseline::WholeOf {
                leaf: None,
                end: None,
                place: None,
            },
        );
        sink.hold_resume_partial(&EntryName::from("linked.bin"), 10)
            .await
            .unwrap();
        assert!(linked.is_symlink(), "the link is left as it is");
        assert!(
            !dst.join("elsewhere.bin").exists(),
            "nothing made where it points"
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("linked.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("linked.bin"), "{outcome:?}");

        let gone = dst.join("gone.bin");
        std::fs::write(&gone, b"0123456789").unwrap();
        let found = crate::moved::Version::of(&std::fs::metadata(&gone).unwrap());
        std::fs::remove_file(&gone).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("gone.bin"),
            ResumeBaseline::WholeOf {
                leaf: Some(found),
                end: Some(found),
                place: None,
            },
        );
        sink.hold_resume_partial(&EntryName::from("gone.bin"), 10)
            .await
            .unwrap();
        let made = std::fs::metadata(&gone).expect("a fresh partial at the empty name");
        assert_eq!(made.len(), 11, "unfinished");
    }

    /// cr-ecm30-1: a wire resume sent whole carries what decided it — the
    /// file found at the name, or nothing — and its hold replaces that and
    /// nothing else: a file come to the name after the comparison, in place
    /// of the one compared or where there was none, is left as it is, and
    /// the file fails. Looked at only by the hold, the newcomer was taken
    /// for what prompted the whole-file send, and replaced.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_wires_whole_resume_leaves_what_came_after_the_comparison() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let replaced = dst.join("replaced.bin");
        std::fs::write(&replaced, b"0123456789").unwrap();
        let compared = crate::moved::Version::of(&std::fs::metadata(&replaced).unwrap());
        std::fs::write(tmp.path().join("theirs"), b"theirs").unwrap();
        std::fs::rename(tmp.path().join("theirs"), &replaced).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("replaced.bin"),
            ResumeBaseline::WholeOf {
                leaf: Some(compared),
                end: Some(compared),
                place: None,
            },
        );
        let appeared = dst.join("appeared.bin");
        std::fs::write(&appeared, b"appeared").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("appeared.bin"),
            ResumeBaseline::WholeOf {
                leaf: None,
                end: None,
                place: None,
            },
        );
        for (name, at, theirs) in [
            ("replaced.bin", &replaced, &b"theirs"[..]),
            ("appeared.bin", &appeared, &b"appeared"[..]),
        ] {
            sink.hold_resume_partial(&EntryName::from(name), 10)
                .await
                .unwrap();
            assert_eq!(std::fs::read(at).unwrap(), theirs, "{name}: left as it is");
            let outcome = sink
                .write_payload(PreparedPayload::FileBlockComplete {
                    name: crate::entry_name::EntryName::from(name.to_string()),
                    total_size: 10,
                    mtime_seconds: 0,
                    permissions: 0o600,
                    windows_metadata: None,
                })
                .await
                .unwrap();
            assert!(outcome.file_failed(name), "{name}: {outcome:?}");
            assert_eq!(std::fs::read(at).unwrap(), theirs, "{name}");
        }
    }

    /// cr-ecm29-2: the wire's fresh partial replaces what its look found: a
    /// file come to the name after it is left as it is, and the file fails.
    /// Looked at again when the partial was made, the newcomer was replaced.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_wires_fresh_partial_leaves_a_file_come_since_its_look() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        {
            let (to, aside) = (at.clone(), tmp.path().join("theirs"));
            crate::copy::BEFORE_A_FRESH_PARTIAL_IS_MADE_HOOKS
                .lock()
                .unwrap()
                .push((
                    at.clone(),
                    std::sync::Arc::new(move |_: &std::path::Path| {
                        std::fs::write(&aside, b"theirs").unwrap();
                        std::fs::rename(&aside, &to).unwrap();
                    }),
                ));
        }
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        crate::copy::BEFORE_A_FRESH_PARTIAL_IS_MADE_HOOKS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        held.unwrap();
        assert_eq!(std::fs::read(&at).unwrap(), b"theirs", "left as it is");
        assert_eq!(
            std::fs::read_dir(&dst).unwrap().count(),
            1,
            "nothing left beside it"
        );
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(std::fs::read(&at).unwrap(), b"theirs");
    }

    /// cr-ecm23-1, D-2026-11-23-1: a fresh partial for the wire is known —
    /// which file it is — before the hold has it: a look that fails removes
    /// it, nothing at the name looks finished, and the file fails. Learned
    /// after, it left the destination eleven bytes of nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_partial_is_known_before_it_takes_the_name() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(&EntryName::from("r.bin"), ResumeBaseline::Whole);
        IDENTITY_FAULTS.lock().unwrap().push(at.clone());
        let held = sink
            .hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await;
        IDENTITY_FAULTS.lock().unwrap().retain(|fault| fault != &at);
        held.unwrap();
        assert!(!at.exists(), "nothing at the name that looks finished");
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0, "nothing left");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert!(!at.exists());
    }

    /// cr-ecm22-3: a hold that cannot learn which file it holds fails the
    /// file: its completion is refused. The look's failure was dropped, and
    /// with it the completion's check that the file is still the one at the
    /// name — reported complete, whatever stood there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hold_that_cannot_tell_its_file_fails_it() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        for (name, baseline) in [
            ("hashed.bin", true),
            ("whole.bin", false),
            ("none.bin", false),
        ] {
            let at = dst.join(name);
            std::fs::write(&at, b"0123456789").unwrap();
            if name != "none.bin" {
                sink.note_resume_baseline(
                    &EntryName::from(name),
                    if baseline {
                        ResumeBaseline::Hashed(crate::moved::Version::of(
                            &std::fs::metadata(&at).unwrap(),
                        ))
                    } else {
                        ResumeBaseline::Whole
                    },
                );
            }
            IDENTITY_FAULTS.lock().unwrap().push(at.clone());
            let held = sink.hold_resume_partial(&EntryName::from(name), 10).await;
            IDENTITY_FAULTS.lock().unwrap().retain(|fault| fault != &at);
            held.unwrap();
            let outcome = sink
                .write_payload(PreparedPayload::FileBlockComplete {
                    name: crate::entry_name::EntryName::from(name.to_string()),
                    total_size: 10,
                    mtime_seconds: 0,
                    permissions: 0o600,
                    windows_metadata: None,
                })
                .await
                .unwrap();
            assert!(outcome.file_failed(name), "{name}: {outcome:?}");
        }
    }

    /// cr-ecm34-4: a source that fails a record keeps the account of what
    /// the destination left — for a discarding writer whose destination
    /// failure left its copy, and for a resume whose held failure did: the
    /// source's reason first, the destination's after it, and the flag.
    #[tokio::test]
    async fn a_sources_abort_keeps_what_the_destination_left() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let left = || {
            eyre::eyre!("cannot make it").wrap_err(LeftInPlace(format!(
                "{INCOMPLETE_LEFT_IN_PLACE}: it could not be removed"
            )))
        };
        let writer = FsRecordWriter::new(
            &sink,
            make_file_header("d.bin", 4),
            dst.join("d.bin"),
            FsRecordMode::Discard(left()),
        );
        let outcome = Box::new(writer).abort("source: read error").await.unwrap();
        assert!(outcome.failures[0].left_in_place, "{outcome:?}");
        assert!(outcome.left_in_place_holds("d.bin"));
        assert!(outcome.failures[0]
            .reason
            .starts_with("source: read error; "));
        // A discarding writer whose failure left nothing says nothing left.
        let writer = FsRecordWriter::new(
            &sink,
            make_file_header("n.bin", 4),
            dst.join("n.bin"),
            FsRecordMode::Discard(eyre::eyre!("cannot make it")),
        );
        let outcome = Box::new(writer).abort("source: read error").await.unwrap();
        assert!(!outcome.failures[0].left_in_place, "{outcome:?}");

        sink.hold_resume_block_failure(&EntryName::from("r.bin"), &left());
        let outcome = sink
            .fail_resume_record(&EntryName::from("r.bin"), "source: read error")
            .await
            .unwrap();
        assert!(outcome.failures[0].left_in_place, "{outcome:?}");
        assert!(outcome.left_in_place_holds("r.bin"));
        assert!(outcome.failures[0]
            .reason
            .starts_with("source: read error; "));
    }

    /// write-failure-ends-pull: a streamed record whose target is open only
    /// to be read, so the writes into it fail for this one file — as a
    /// file-size limit refuses them — with the target made, as
    /// `begin_record` makes it.
    #[cfg(unix)]
    fn a_record_whose_writes_fail<'a>(
        sink: &'a FsTransferSink,
        dst_root: &Path,
        name: &str,
        size: u64,
    ) -> (FsRecordWriter<'a>, PathBuf) {
        let dst = dst_root.join(name);
        std::fs::write(&dst, b"").unwrap();
        let unwritable = tokio::fs::File::from_std(std::fs::File::open(&dst).unwrap());
        let mut writer = FsRecordWriter::new(
            sink,
            make_file_header(name, size),
            dst.clone(),
            FsRecordMode::Real {
                file: Some(unwritable),
            },
        );
        writer.own = std::fs::metadata(&dst)
            .ok()
            .as_ref()
            .and_then(file_identity);
        (writer, dst)
    }

    /// write-failure-ends-pull: a write into a streamed record's target that
    /// fails for this one file fails that record. The rest of the body is
    /// read to its end and no further — the stream stays in step, the next
    /// record's bytes untouched — the target is removed as every failed
    /// write's is, and commit reports the file failed. The write used to be
    /// returned, and ended the session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_that_fails_for_one_file_fails_its_record_and_reads_the_rest() {
        use tokio::io::AsyncReadExt as _;
        // Several of the receive path's chunks, so the failure meets the
        // copy and not only the flush after it.
        const BODY: u64 = 8 * crate::remote::transfer::data_plane::RECEIVE_CHUNK_SIZE as u64;
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst_root.clone(),
            FsSinkConfig::default(),
        );
        let (mut writer, dst) = a_record_whose_writes_fail(&sink, &dst_root, "big.bin", BODY);
        let mut wire = vec![0x5a_u8; BODY as usize];
        wire.extend_from_slice(b"the next record");
        let mut stream: &[u8] = &wire;
        let mut body = (&mut stream).take(BODY);
        let got = writer
            .write_from(&mut body)
            .await
            .expect("one file's failed write does not end the stream");
        assert_eq!(got, BODY, "the whole body is read");
        assert_eq!(stream, b"the next record", "and nothing past it");
        let outcome = Box::new(writer).commit().await.expect("a per-file outcome");
        assert!(outcome.file_failed("big.bin"), "{outcome:?}");
        assert!(
            outcome.removed_incomplete().contains("big.bin".as_bytes()),
            "{outcome:?}"
        );
        assert!(!outcome.failures[0].left_in_place, "{outcome:?}");
        assert!(!dst.exists(), "the failed write's target is removed");
    }

    /// write-failure-ends-pull: the same through the writer's chunk path
    /// (`write`): the chunk that fails, and those after it, are taken and
    /// dropped, and the record fails at commit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_chunk_that_fails_for_one_file_fails_its_record_at_commit() {
        const CHUNK: usize = 4 * 1024 * 1024;
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst_root.clone(),
            FsSinkConfig::default(),
        );
        let (mut writer, dst) =
            a_record_whose_writes_fail(&sink, &dst_root, "big.bin", 3 * CHUNK as u64);
        for _ in 0..3 {
            writer
                .write(&vec![0x5a_u8; CHUNK])
                .await
                .expect("one file's failed write does not end the stream");
        }
        assert_eq!(writer.written(), 3 * CHUNK as u64, "every chunk is taken");
        let outcome = Box::new(writer).commit().await.expect("a per-file outcome");
        assert!(outcome.file_failed("big.bin"), "{outcome:?}");
        assert!(!dst.exists(), "the failed write's target is removed");
    }

    /// write-failure-ends-pull: a write the volume refuses for want of room
    /// — a full volume (`ENOSPC`), an exhausted quota (`EDQUOT`), told by
    /// the error's kind — is not one file's: it is returned, and ends the
    /// session as it did (whether it should is the owner's question),
    /// with the record's target still the writer's to settle. A limit on one
    /// file's size (`EFBIG`) is that file's.
    #[tokio::test]
    async fn a_write_with_no_room_left_is_not_one_files_failure() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst_root.clone(),
            FsSinkConfig::default(),
        );
        for (kind, one_files) in [
            (std::io::ErrorKind::StorageFull, false),
            (std::io::ErrorKind::QuotaExceeded, false),
            (std::io::ErrorKind::FileTooLarge, true),
        ] {
            let name = format!("{kind:?}.bin");
            let dst = dst_root.join(&name);
            std::fs::write(&dst, b"").unwrap();
            let file = tokio::fs::File::from_std(
                std::fs::OpenOptions::new().write(true).open(&dst).unwrap(),
            );
            let mut writer = FsRecordWriter::new(
                &sink,
                make_file_header(&name, 4),
                dst.clone(),
                FsRecordMode::Real { file: Some(file) },
            );
            let failed = writer
                .fail_write(
                    eyre::Report::new(std::io::Error::from(kind))
                        .wrap_err(format!("writing {}", dst.display())),
                )
                .await;
            assert_eq!(failed.is_ok(), one_files, "{kind:?}: {failed:?}");
            assert_eq!(
                matches!(writer.mode, FsRecordMode::Failed { .. }),
                one_files,
                "{kind:?}"
            );
            drop(writer);
        }
    }

    /// write-failure-ends-pull, on a real device: `/dev/full` answers every
    /// write with `ENOSPC`, and the record's copy returns it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_record_written_to_a_full_volume_still_ends_the_session() {
        use tokio::io::AsyncReadExt as _;
        const BODY: u64 = 4 * crate::remote::transfer::data_plane::RECEIVE_CHUNK_SIZE as u64;
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&dst_root).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst_root.clone(),
            FsSinkConfig::default(),
        );
        let full = tokio::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .await
            .unwrap();
        let mut writer = FsRecordWriter::new(
            &sink,
            make_file_header("full.bin", BODY),
            dst_root.join("full.bin"),
            FsRecordMode::Real { file: Some(full) },
        );
        let wire = vec![0x5a_u8; BODY as usize];
        let mut stream: &[u8] = &wire;
        let mut body = (&mut stream).take(BODY);
        let error = writer
            .write_from(&mut body)
            .await
            .expect_err("a full volume ends the session");
        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull)),
            "{error:#}"
        );
    }

    /// cr-ecm40-6, manifest-key-display-text: two failures of one exact
    /// name are one entry for two failures, and the exact set says it is
    /// incomplete; a name and its twin of one text are two entries, whole.
    #[test]
    fn one_name_failed_twice_leaves_the_set_incomplete_and_twins_do_not() {
        let mut outcome = SinkOutcome::default();
        outcome.record_known_failure("dup\u{FFFD}", None, "source: missing at retry");
        outcome.record_failure("dup\u{FFFD}", "denied");
        let (paths, _, truncated) = outcome.wire_failed_identities();
        assert_eq!(paths.len(), 1);
        assert!(truncated, "two failures in one entry: incomplete");
        let mut twins = SinkOutcome::default();
        twins.record_known_failure("dup\u{FFFD}", None, "source: missing at retry");
        twins.record_failure(EntryName::of("dup\u{FFFD}", Some(b"dup\xff")), "denied");
        let (paths, _, truncated) = twins.wire_failed_identities();
        assert_eq!(paths.len(), 2);
        assert!(!truncated);
    }

    /// cr-ecm39-1: a known text failure and a write site's failure of a
    /// byte-named sibling of its spelling are two failures, each by its own
    /// identity: naming the write site's from the manifest leaves the known
    /// one. Marked known by the text, neither was named, and they were saved
    /// as one.
    #[test]
    fn a_known_text_and_a_sibling_of_its_spelling_are_two_failures() {
        let mut outcome = SinkOutcome::default();
        outcome.record_known_failure("dup\u{FFFD}", None, "source: missing at retry");
        outcome.record_failure(EntryName::of("dup\u{FFFD}", Some(b"dup\xff")), "denied");
        let named = outcome;
        assert!(!named.has_unnamed_failures());
        let (paths, mut raw, truncated) = named.wire_failed_identities();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(!truncated);
        raw.sort();
        assert_eq!(raw, [Vec::new(), b"dup\xff".to_vec()]);
        assert_eq!(named.failures[0].raw_relative_path, None);
        assert_eq!(
            named.failures[1].raw_relative_path,
            Some(b"dup\xff".to_vec())
        );
    }

    /// cr-ecm38-5: a "not known" failure whose shortened entry is linked to
    /// its exact name is said by the report: the leftover account stays
    /// exact. Counted unsaid, it withheld an eligible retry under
    /// --ignore-existing.
    #[test]
    fn a_linked_unknown_is_said() {
        let long = format!("{}/name.bin", "d".repeat(MAX_FAILURE_PATH_BYTES + 500));
        let mut outcome = SinkOutcome::default();
        outcome.merge_failures(&SinkOutcome::failed_unknown(long, "unseen"));
        let (paths, raw, _) = outcome.wire_failed_identities();
        let wired = outcome.wire_failures_linked(&paths, &raw);
        assert!(wired[0].path_shortened && wired[0].left_unknown);
        assert_eq!(wired[0].failed_path_at, 1);
        assert!(!outcome.wire_left_account(&wired).2, "the account is exact");
    }

    /// cr-ecm38-6: a rendering — a path already shortened — takes no link,
    /// even where another file bears it as its name; that file's own entry
    /// takes its link.
    #[test]
    fn a_rendering_takes_no_link() {
        let rendering = FileFailure {
            relative_path: "x".into(),
            reason: "r".into(),
            path_shortened: true,
            ..FileFailure::default()
        };
        let named = FileFailure {
            relative_path: "x".into(),
            reason: "r".into(),
            ..FileFailure::default()
        };
        let wired = failures_to_report(&[rendering, named], &["x".to_string()], &[]);
        assert_eq!(wired[0].failed_path_at, 0, "no identity, no link");
        assert_eq!(wired[1].failed_path_at, 1);
    }

    /// cr-ecm37-5: a failure whose path the wire shortens is linked to its
    /// exact name in the summary's list and read back as it; unlinked, it
    /// stays shortened and says so.
    #[test]
    fn a_shortened_failure_is_read_back_as_its_exact_name() {
        let long = format!("{}/name.bin", "d".repeat(MAX_FAILURE_PATH_BYTES + 500));
        let mut outcome = SinkOutcome::default();
        outcome.record_failure(long.clone(), "source: missing");
        let (paths, raw, _) = outcome.wire_failed_identities();
        let wired = outcome.wire_failures_linked(&paths, &raw);
        assert!(wired[0].path_shortened);
        assert_eq!(wired[0].failed_path_at, 1);
        let read = failures_from_report(&wired, &paths, &raw);
        assert_eq!(read[0].relative_path, long);
        assert!(!read[0].path_shortened);
        let unlinked = failures_from_report(&outcome.wire_failures(), &[], &[]);
        assert!(unlinked[0].path_shortened);
    }

    /// cr-ecm37-3: a failure whose disposition is not known is said by its
    /// report entry; past the report's cap, where no entry carries it, the
    /// leftover account is inexact.
    #[test]
    fn an_unknown_past_the_report_makes_the_left_account_inexact() {
        let mut said = SinkOutcome::default();
        said.merge_failures(&SinkOutcome::failed_unknown("u.bin", "unseen"));
        let reported = said.wire_failures();
        assert!(reported[0].left_unknown);
        assert!(!said.wire_left_account(&reported).2);

        let mut past = SinkOutcome::default();
        for n in 0..MAX_REPORTED_FILE_FAILURES {
            past.record_failure(format!("f{n}"), "denied");
        }
        past.merge_failures(&SinkOutcome::failed_unknown("u.bin", "unseen"));
        let reported = past.wire_failures();
        assert!(reported.iter().all(|failure| !failure.left_unknown));
        assert!(past.wire_left_account(&reported).2);
    }

    /// cr-ecm36-3: a failure whose path the report shortens says so on the
    /// wire, and reads back saying so.
    #[test]
    fn a_shortened_path_says_it_was_shortened() {
        let long = format!("{}/name.bin", "d".repeat(MAX_FAILURE_PATH_BYTES + 500));
        let mut outcome = SinkOutcome::default();
        outcome.record_failure(long.clone(), "source: missing");
        outcome.record_failure("short.bin", "source: missing");
        let wire: Vec<crate::generated::FileFailure> =
            outcome.failures.iter().map(FileFailure::to_wire).collect();
        assert!(wire[0].path_shortened);
        assert_ne!(wire[0].relative_path, long);
        assert!(!wire[1].path_shortened);
        assert!(FileFailure::from_wire(&wire[0]).path_shortened);
    }

    /// cr-ecm36-4: seventy failed names of one text are seventy entries,
    /// each by its own bytes: none is counted unnamed, and the exact set in
    /// wire form names every one. Keyed by the text, they were one entry,
    /// the rest unnamed, and the retry refused.
    #[test]
    fn many_names_of_one_text_are_each_their_own_failure() {
        let mut outcome = SinkOutcome::default();
        for n in 0..70u8 {
            let mut raw = b"dup".to_vec();
            raw.push(0x80 + n);
            outcome.record_named_failure("dup\u{FFFD}", Some(raw), "denied");
        }
        assert!(!outcome.has_unnamed_failures());
        let (paths, raw, truncated) = outcome.wire_failed_identities();
        assert!(!truncated);
        assert_eq!(paths.len(), 70);
        let distinct: std::collections::HashSet<&Vec<u8>> = raw.iter().collect();
        assert_eq!(distinct.len(), 70, "each by its own bytes");
    }

    /// cr-ecm35-4: a record the source closes failed, whose fresh partial this
    /// run made and holds, says the partial is left — one byte longer than
    /// its source, for the next run to resume. It was reported as leaving
    /// nothing; and one that reused the hashed file says nothing left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_resume_record_says_the_partial_it_made_is_left() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from("fresh.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("fresh.bin"), 8)
            .await
            .unwrap();
        assert_eq!(sink.held_resume_partials(), 1, "made and held");
        let outcome = sink
            .fail_resume_record(&EntryName::from("fresh.bin"), "source: read error")
            .await
            .unwrap();
        assert!(outcome.failures[0].left_in_place, "{outcome:?}");
        assert!(outcome.left_in_place_holds("fresh.bin"));
        assert_eq!(std::fs::metadata(dst.join("fresh.bin")).unwrap().len(), 9);

        let at = dst.join("hashed.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("hashed.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        sink.hold_resume_partial(&EntryName::from("hashed.bin"), 10)
            .await
            .unwrap();
        let outcome = sink
            .fail_resume_record(&EntryName::from("hashed.bin"), "source: read error")
            .await
            .unwrap();
        assert!(!outcome.failures[0].left_in_place, "{outcome:?}");
    }

    /// cr-ecm36-5: a failed resume record says what stands at the name as it
    /// closes. A partial this run made, a block's failure held for it, is
    /// left — it was reported nothing left — and one gone from the name
    /// before the record closed left nothing — it was reported left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_resume_record_says_what_stands_as_it_closes() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from("errored.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("errored.bin"), 8)
            .await
            .unwrap();
        sink.hold_resume_block_failure(
            &EntryName::from("errored.bin"),
            &eyre::eyre!("block write: I/O error"),
        );
        let outcome = sink
            .fail_resume_record(&EntryName::from("errored.bin"), "source: read error")
            .await
            .unwrap();
        assert!(outcome.failures[0].left_in_place, "{outcome:?}");
        assert_eq!(std::fs::metadata(dst.join("errored.bin")).unwrap().len(), 9);

        sink.note_resume_baseline(&EntryName::from("gone.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("gone.bin"), 8)
            .await
            .unwrap();
        std::fs::remove_file(dst.join("gone.bin")).unwrap();
        let outcome = sink
            .fail_resume_record(&EntryName::from("gone.bin"), "source: read error")
            .await
            .unwrap();
        assert!(!outcome.failures[0].left_in_place, "{outcome:?}");
        assert!(!outcome.left_in_place_holds("gone.bin"));
    }

    /// cr-ecm37-3: a resume record that closes where the destination cannot
    /// be looked at — the search permission of its file's directory taken —
    /// says that what it left is not known, and its outcome holds it so.
    /// Taken for gone, it was reported nothing left while its partial stood.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resume_record_closing_unseen_says_not_known() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: a directory's permissions do not bind the superuser");
            return;
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        sink.note_resume_baseline(&EntryName::from("sub/hidden.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("sub/hidden.bin"), 8)
            .await
            .unwrap();
        std::fs::set_permissions(dst.join("sub"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let outcome = sink
            .fail_resume_record(&EntryName::from("sub/hidden.bin"), "source: read error")
            .await;
        std::fs::set_permissions(dst.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcome = outcome.unwrap();
        assert!(outcome.failures[0].left_unknown, "{outcome:?}");
        assert!(!outcome.failures[0].left_in_place);
        assert!(outcome.left_unknown_holds("sub/hidden.bin"));
        assert_eq!(
            std::fs::metadata(dst.join("sub/hidden.bin")).unwrap().len(),
            9,
            "the partial stands"
        );
    }

    /// cr-ecm22-5: a record the source closes failed lets its partial go —
    /// the handle its hold took is closed, as a completion closes it — and
    /// leaves it unstamped. It was kept to the session's end, a descriptor
    /// for every file the source failed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_resume_record_lets_its_partial_go() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let at = dst.join("r.bin");
        std::fs::write(&at, b"0123456789").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("r.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap())),
        );
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        assert_eq!(sink.held_resume_partials(), 1);
        let outcome = sink
            .fail_resume_record(&EntryName::from("r.bin"), "source: read error")
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(sink.held_resume_partials(), 0, "let go");
        assert_eq!(
            std::fs::metadata(&at).unwrap().len(),
            11,
            "unstamped, one byte longer than its source"
        );
    }

    /// cr-ecm21-1: a completion no block came before — every block matched
    /// — has its partial first, by the hashes' word: an owner's read-only
    /// file is made writable through what holds it and stamped (it failed
    /// with `Permission denied`), and one put at the name since is not cut
    /// or stamped (it was). And a block that carries nothing touches
    /// nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resume_with_no_block_has_its_partial_and_an_empty_block_has_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let complete = |rel: &str| PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from(rel.to_string()),
            total_size: 10,
            mtime_seconds: 1_600_000_000,
            permissions: 0o644,
            windows_metadata: None,
        };
        let ro = dst.join("ro.bin");
        std::fs::write(&ro, b"0123456789").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("ro.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&ro).unwrap())),
        );
        let outcome = sink.write_payload(complete("ro.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(&ro).unwrap(), b"0123456789");
        assert_eq!(
            std::fs::metadata(&ro).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let replaced = dst.join("replaced.bin");
        std::fs::write(&replaced, b"0123456789").unwrap();
        sink.note_resume_baseline(
            &EntryName::from("replaced.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(
                &std::fs::metadata(&replaced).unwrap(),
            )),
        );
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody else's").unwrap();
        std::fs::rename(&theirs, &replaced).unwrap();
        let outcome = sink.write_payload(complete("replaced.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&replaced).unwrap(), b"somebody else's");

        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("untouched.bin".to_string()),
            offset: 0,
            bytes: Vec::new(),
        })
        .await
        .unwrap();
        assert!(
            !dst.join("untouched.bin").exists(),
            "an empty block makes nothing"
        );
    }

    /// cr-ecm21-5: a volume that refuses writes, met at a resume's hold,
    /// ends the session — as a block that meets it does (cr-pfc2-1). It was
    /// held as one file's failure, and the receiver went on draining
    /// payloads into a destination that took none. One file's own failure
    /// there stays that file's.
    #[tokio::test]
    async fn a_volume_that_refuses_writes_at_a_hold_ends_the_session() {
        struct Unfaulted(Vec<PathBuf>);
        impl Drop for Unfaulted {
            fn drop(&mut self) {
                if let Ok(mut faults) = HOLD_FAULTS.lock() {
                    faults.retain(|(at, _)| !self.0.contains(at));
                }
            }
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let (read_only, one) = (dst.join("ro.bin"), dst.join("one.bin"));
        let _unfaulted = {
            let mut faults = HOLD_FAULTS.lock().unwrap();
            faults.push((read_only.clone(), std::io::ErrorKind::ReadOnlyFilesystem));
            faults.push((one.clone(), std::io::ErrorKind::PermissionDenied));
            Unfaulted(vec![read_only, one])
        };
        sink.note_resume_baseline(&EntryName::from("ro.bin"), ResumeBaseline::Whole);
        assert!(
            sink.hold_resume_partial(&EntryName::from("ro.bin"), 4)
                .await
                .is_err(),
            "a read-only volume ends the session"
        );
        sink.note_resume_baseline(&EntryName::from("one.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("one.bin"), 4)
            .await
            .expect("one file's own failure is that file's");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("one.bin".to_string()),
                total_size: 4,
                mtime_seconds: 0,
                permissions: 0o600,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
    }

    /// cr-ecm21-3: a wire resume nothing was hashed of, through a link at
    /// its name, replaces the file the link names with a fresh private
    /// partial and keeps the link; and where no fresh partial can be put
    /// beside it, it is left exactly as it stands. It was cut to nothing
    /// through the link before its mode could be set.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wire_partial_through_a_link_is_replaced_whole_or_not_at_all() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        struct Reopened(PathBuf);
        impl Drop for Reopened {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let real = dst.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("named.bin"), b"old content").unwrap();
        std::os::unix::fs::symlink("real/named.bin", dst.join("link.bin")).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let before = std::fs::metadata(real.join("named.bin")).unwrap().ino();
        // cr-ecm31-6: held open, so that its number cannot be given to the
        // fresh partial — a number freed may be given again at once (ext4).
        let _held = std::fs::File::open(real.join("named.bin")).unwrap();
        sink.note_resume_baseline(&EntryName::from("link.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("link.bin"), 4)
            .await
            .unwrap();
        assert!(dst.join("link.bin").is_symlink(), "the link stays");
        let named = std::fs::metadata(real.join("named.bin")).unwrap();
        assert_ne!(named.ino(), before, "a fresh partial in its place");
        assert_eq!(named.permissions().mode() & 0o777, 0o600);

        std::fs::write(real.join("kept.bin"), b"kept as it was").unwrap();
        std::os::unix::fs::symlink("real/kept.bin", dst.join("kept.bin")).unwrap();
        let _reopened = Reopened(real.clone());
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(real.join("probe"), b"").is_ok() {
            eprintln!("skipped: this process is not barred by a directory's mode");
            return;
        }
        sink.note_resume_baseline(&EntryName::from("kept.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("kept.bin"), 4)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(real.join("kept.bin")).unwrap(),
            b"kept as it was",
            "left as it stood"
        );
    }

    /// cr-ecm20-1: a wire resume's hold, its blocks and its completion are
    /// of ONE file — the file whose blocks were hashed. Changed after it
    /// was hashed: nothing is written, and the file fails. Replaced after
    /// the hold, before a block, or before the completion: the other file
    /// is whole — not written, cut, or stamped — and the file fails. Each
    /// was patched, or reported complete, with bytes it never had.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wire_resume_works_on_the_file_it_hashed_and_no_other() {
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let block = |rel: &str| PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from(rel.to_string()),
            offset: 0,
            bytes: b"XY".to_vec(),
        };
        let complete = |rel: &str| PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from(rel.to_string()),
            total_size: 10,
            mtime_seconds: 0,
            permissions: 0o600,
            windows_metadata: None,
        };
        let hashed = |name: &str| {
            let at = dst.join(name);
            std::fs::write(&at, b"0123456789").unwrap();
            ResumeBaseline::Hashed(crate::moved::Version::of(&std::fs::metadata(&at).unwrap()))
        };
        let theirs = |name: &str, holds: &[u8]| {
            let made = tmp.path().join(format!("theirs-{name}"));
            std::fs::write(&made, holds).unwrap();
            std::fs::rename(&made, dst.join(name)).unwrap();
        };

        // Changed after it was hashed: as many bytes, its time put back.
        let baseline = hashed("changed.bin");
        let at = dst.join("changed.bin");
        let was = std::fs::metadata(&at).unwrap().modified().unwrap();
        std::fs::write(&at, b"abcdefghij").unwrap();
        std::fs::set_times(&at, std::fs::FileTimes::new().set_modified(was)).unwrap();
        sink.note_resume_baseline(&EntryName::from("changed.bin"), baseline);
        sink.hold_resume_partial(&EntryName::from("changed.bin"), 10)
            .await
            .unwrap();
        sink.write_payload(block("changed.bin")).await.unwrap();
        let outcome = sink.write_payload(complete("changed.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "changed: {outcome:?}");
        assert_eq!(
            std::fs::read(&at).unwrap(),
            b"abcdefghij",
            "changed: not written"
        );

        // Replaced after the hold, before its block.
        sink.note_resume_baseline(&EntryName::from("replaced.bin"), hashed("replaced.bin"));
        sink.hold_resume_partial(&EntryName::from("replaced.bin"), 10)
            .await
            .unwrap();
        theirs("replaced.bin", b"somebody's");
        sink.write_payload(block("replaced.bin")).await.unwrap();
        let outcome = sink.write_payload(complete("replaced.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "replaced: {outcome:?}");
        assert_eq!(
            std::fs::read(dst.join("replaced.bin")).unwrap(),
            b"somebody's"
        );

        // Replaced after its block, before the completion.
        sink.note_resume_baseline(&EntryName::from("late.bin"), hashed("late.bin"));
        sink.hold_resume_partial(&EntryName::from("late.bin"), 10)
            .await
            .unwrap();
        sink.write_payload(block("late.bin")).await.unwrap();
        theirs("late.bin", b"somebody else's, longer");
        let outcome = sink.write_payload(complete("late.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "late: {outcome:?}");
        assert_eq!(
            std::fs::read(dst.join("late.bin")).unwrap(),
            b"somebody else's, longer",
            "late: not cut"
        );

        // Replaced as it is completed, once it was cut and stamped.
        sink.note_resume_baseline(&EntryName::from("last.bin"), hashed("last.bin"));
        sink.hold_resume_partial(&EntryName::from("last.bin"), 10)
            .await
            .unwrap();
        sink.write_payload(block("last.bin")).await.unwrap();
        let _hooked = {
            let (made, at) = (tmp.path().join("theirs-last"), dst.join("last.bin"));
            std::fs::write(&made, b"somebody's last").unwrap();
            AFTER_CLAIM_HOOKS.lock().unwrap().push((
                at.clone(),
                Arc::new(move |_: &Path| {
                    let _ = std::fs::rename(&made, &at);
                }),
            ));
            Hooked(dst.join("last.bin"))
        };
        let outcome = sink.write_payload(complete("last.bin")).await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "last: {outcome:?}");
        assert_eq!(
            std::fs::read(dst.join("last.bin")).unwrap(),
            b"somebody's last"
        );
    }

    /// cr-ecm20-2: the writer makes a wire resume's partial safe before a
    /// block patches it. One that was hashed is made private (600) in
    /// place; one nothing was hashed of is replaced by a fresh private
    /// partial — a reader who had it open keeps only what it held; and one
    /// that can be had neither way is not written at all, and fails at its
    /// completion record.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wire_partial_is_made_safe_by_its_writer_or_not_written() {
        use std::io::Read as _;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        struct Reopened(PathBuf);
        impl Drop for Reopened {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let hashed = dst.join("hashed.bin");
        std::fs::write(&hashed, b"0123456789").unwrap();
        std::fs::set_permissions(&hashed, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&hashed).unwrap();
        sink.note_resume_baseline(
            &EntryName::from("hashed.bin"),
            ResumeBaseline::Hashed(crate::moved::Version::of(&before)),
        );
        sink.hold_resume_partial(&EntryName::from("hashed.bin"), 10)
            .await
            .unwrap();
        assert_eq!(mode_of(&hashed), 0o600, "made private in place");
        assert_eq!(std::fs::metadata(&hashed).unwrap().ino(), before.ino());
        assert_eq!(std::fs::metadata(&hashed).unwrap().len(), 11);

        let whole = dst.join("whole.bin");
        std::fs::write(&whole, b"old content").unwrap();
        std::fs::set_permissions(&whole, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&whole).unwrap().ino();
        let mut reader = std::fs::File::open(&whole).unwrap();
        sink.note_resume_baseline(&EntryName::from("whole.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("whole.bin"), 10)
            .await
            .unwrap();
        assert_ne!(
            std::fs::metadata(&whole).unwrap().ino(),
            before,
            "a fresh partial"
        );
        assert_eq!(mode_of(&whole), 0o600);
        let mut held = Vec::new();
        reader.read_to_end(&mut held).unwrap();
        assert_eq!(held, b"old content", "the reader keeps what it held");

        let closed = dst.join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(closed.join("kept.bin"), b"kept as it was").unwrap();
        let _reopened = Reopened(closed.clone());
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(closed.join("probe"), b"").is_ok() {
            eprintln!("skipped: this process is not barred by a directory's mode");
            return;
        }
        sink.note_resume_baseline(&EntryName::from("closed/kept.bin"), ResumeBaseline::Whole);
        sink.hold_resume_partial(&EntryName::from("closed/kept.bin"), 4)
            .await
            .unwrap();
        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("closed/kept.bin".to_string()),
            offset: 0,
            bytes: b"new!".to_vec(),
        })
        .await
        .unwrap();
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("closed/kept.bin".to_string()),
                total_size: 4,
                mtime_seconds: 0,
                permissions: 0o644,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(
            std::fs::read(closed.join("kept.bin")).unwrap(),
            b"kept as it was",
            "not written"
        );
    }

    /// cr-ecm19-4: a partial the wire resume works on is private and
    /// writable by its owner (600) while blocks patch it: one held before
    /// the first block — made now, and private from the moment it exists,
    /// or there already — and one a block write makes. They kept what
    /// they had — a destination of mode 644 stayed 644 while blocks of a
    /// private file landed in it — or were made with the usual mask.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wire_partial_is_private_while_blocks_patch_it() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = WHILE_A_FILE_IS_MADE_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let fresh = tmp.path().join("fresh");
        let seen: Arc<std::sync::Mutex<Option<u32>>> = Arc::default();
        let _hooked = {
            let seen = Arc::clone(&seen);
            WHILE_A_FILE_IS_MADE_HOOKS.lock().unwrap().push((
                fresh.clone(),
                Arc::new(move |at: &Path| {
                    *seen.lock().unwrap() =
                        Some(std::fs::metadata(at).unwrap().permissions().mode() & 0o777);
                }),
            ));
            Hooked(fresh.clone())
        };
        hold_partial_unfinished(&fresh, 10, None).unwrap();
        let made_as = seen.lock().unwrap().expect("the seam ran");
        assert_eq!(made_as & 0o077, 0, "made as {made_as:o}");
        assert_eq!(mode_of(&fresh), 0o600);

        let there = tmp.path().join("there");
        std::fs::write(&there, b"old").unwrap();
        std::fs::set_permissions(&there, std::fs::Permissions::from_mode(0o644)).unwrap();
        hold_partial_unfinished(&there, 10, None).unwrap();
        assert_eq!(mode_of(&there), 0o600);

        let by_a_block = tmp.path().join("by-a-block");
        patch_file_block(&by_a_block, 0, b"0123".to_vec())
            .await
            .unwrap();
        assert_eq!(mode_of(&by_a_block) & 0o077, 0);
    }

    /// cr-ecm20-4: a local resume is delivered only while what it wrote is
    /// what the name holds. A file renamed over the name once the blocks
    /// are written is not given the copy's time, and the copy says it did
    /// not land; it was stamped by name, and reported done.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_resume_lands_only_where_its_own_file_stands() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("r.bin"), b"0123456789").unwrap();
        std::fs::set_times(
            src.join("r.bin"),
            std::fs::FileTimes::new()
                .set_modified(crate::wire_metadata::system_time_of(1_600_000_000)),
        )
        .unwrap();
        std::fs::write(dst.join("r.bin"), b"01234abcde").unwrap();
        std::fs::set_permissions(dst.join("r.bin"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's").unwrap();
        std::fs::set_times(
            &theirs,
            std::fs::FileTimes::new()
                .set_modified(crate::wire_metadata::system_time_of(1_500_000_000)),
        )
        .unwrap();
        let _hooked = {
            let (theirs, at) = (theirs.clone(), dst.join("r.bin"));
            let seen = std::sync::atomic::AtomicUsize::new(0);
            AFTER_CLAIM_HOOKS.lock().unwrap().push((
                at.clone(),
                Arc::new(move |_: &Path| {
                    // The second moment: the blocks are written.
                    if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                        std::fs::rename(&theirs, &at).unwrap();
                    }
                }),
            ));
            Hooked(dst.join("r.bin"))
        };
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("r.bin", 10)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0].reason.contains(REPLACED_WHILE_WRITTEN),
            "{:?}",
            outcome.failures
        );
        assert_eq!(std::fs::read(dst.join("r.bin")).unwrap(), b"somebody's");
        assert_eq!(
            std::fs::metadata(dst.join("r.bin"))
                .unwrap()
                .modified()
                .unwrap(),
            crate::wire_metadata::system_time_of(1_500_000_000),
            "not given the copy's time"
        );
    }

    /// cr-ecm25-1: a local resume takes no handle to its partial once the
    /// partial is had — two are open while it is copied into: the one it is
    /// written through, carried to its metadata, and the one its cleanup
    /// took while the partial was staged. A third, duplicated once a fresh
    /// partial had replaced the destination, could be refused with the
    /// destination's bytes gone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_local_resume_takes_no_handle_once_its_partial_is_had() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        fn handles_to(path: &Path) -> usize {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|to| to == path))
                .count()
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("r.bin"), b"0123456789").unwrap();
        std::fs::set_permissions(src.join("r.bin"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        std::fs::write(dst.join("r.bin"), b"01234").unwrap();
        std::fs::set_permissions(dst.join("r.bin"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let at = std::fs::canonicalize(dst.join("r.bin")).unwrap();
        let counted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _hooked = {
            let (at, counted) = (at.clone(), Arc::clone(&counted));
            AFTER_CLAIM_HOOKS.lock().unwrap().push((
                dst.join("r.bin"),
                Arc::new(move |_: &Path| counted.lock().unwrap().push(handles_to(&at))),
            ));
            Hooked(dst.join("r.bin"))
        };
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("r.bin", 10)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(dst.join("r.bin")).unwrap(), b"0123456789");
        assert_eq!(
            counted.lock().unwrap().first(),
            Some(&2),
            "the partial written, and its cleanup's"
        );
    }

    /// cr-ecm20-3: a local resume of a read-only source whose metadata
    /// tail fails keeps a partial its retry can write: private and
    /// writable by its owner (600), one byte longer than the source. It
    /// kept the source's mode, read-only, and the retry was refused.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_local_resume_leaves_its_partial_writable() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("ro.bin"), b"sixby!").unwrap();
        std::fs::set_permissions(src.join("ro.bin"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ..FsSinkConfig::default()
            },
        );
        let fault = TailFaultGuard::install(&dst);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("ro.bin", 6)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        let left = std::fs::metadata(dst.join("ro.bin")).unwrap();
        assert_eq!(left.len(), 7, "one byte longer than the source");
        assert_eq!(
            left.permissions().mode() & 0o777,
            0o600,
            "writable for the retry"
        );
        drop(fault);
        let outcome = sink
            .write_payload(PreparedPayload::File(make_file_header("ro.bin", 6)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(dst.join("ro.bin")).unwrap(), b"sixby!");
        assert_eq!(
            std::fs::metadata(dst.join("ro.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }

    /// cr-ecm13-1: under `--ignore-existing` the local route's resume copy
    /// keeps no partial it made itself — the file is removed, and said to
    /// be — so a retry finds nothing there and copies. A file that was
    /// there before is kept unfinished as ever (such a session never
    /// writes one: it is skipped before the sink is asked).
    #[tokio::test]
    async fn a_local_resume_that_keeps_existing_files_leaves_no_partial_of_its_own() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("old.bin"), b"0123456789").unwrap();
        std::fs::write(src.join("new.bin"), b"0123456789").unwrap();
        std::fs::write(dst.join("old.bin"), b"abcdefghij").unwrap();
        let _fault = TailFaultGuard::install(&dst);
        let sink = FsTransferSink::new(
            src.clone(),
            dst.clone(),
            FsSinkConfig {
                resume: true,
                ignore_existing: true,
                ..FsSinkConfig::default()
            },
        );
        let made = sink
            .write_payload(PreparedPayload::File(make_file_header("new.bin", 10)))
            .await
            .unwrap();
        assert_eq!(made.files_failed_total, 1, "{made:?}");
        assert!(!dst.join("new.bin").exists(), "nothing of it stays");
        assert!(
            made.removed_incomplete().contains("new.bin".as_bytes()),
            "{made:?}"
        );
        assert!(
            !made.failures[0].reason.contains(INCOMPLETE_LEFT_IN_PLACE),
            "{:?}",
            made.failures
        );
        assert!(!made.failures[0].left_in_place, "{:?}", made.failures);
        let there = sink
            .write_payload(PreparedPayload::File(make_file_header("old.bin", 10)))
            .await
            .unwrap();
        assert_eq!(there.files_failed_total, 1, "{there:?}");
        // cr-ecm14-2: and were the sink asked all the same, it would not
        // touch the file — its name is taken. (It used to be held one
        // byte longer, as an unfinished copy of this run's.)
        assert!(
            there.failures[0].reason.contains(THE_NAME_IS_TAKEN),
            "{:?}",
            there.failures
        );
        assert_eq!(std::fs::read(dst.join("old.bin")).unwrap(), b"abcdefghij");
    }

    /// cr-ecm14-2: a run that keeps what exists writes by a creation that
    /// fails if the name is taken — by each of the ways a file is written:
    /// copied from this machine, with and without `--resume`, and
    /// streamed. The reviewer's case is a link to nothing at the path: a
    /// plain creation writes THROUGH it and makes what it names. Here the
    /// file fails, in words that say why, the link stays, what it names
    /// is not made, and nothing of this run's is left. A name that is
    /// free is written as ever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_keeps_what_exists_writes_through_no_link() {
        for resume in [false, true] {
            let tmp = tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            for name in ["taken.bin", "free.bin", "streamed.bin", "stream_free.bin"] {
                std::fs::write(src.join(name), b"0123456789").unwrap();
            }
            for name in ["taken.bin", "streamed.bin"] {
                std::os::unix::fs::symlink(format!("made-{name}"), dst.join(name)).unwrap();
            }
            let sink = FsTransferSink::new(
                src.clone(),
                dst.clone(),
                FsSinkConfig {
                    resume,
                    ignore_existing: true,
                    ..FsSinkConfig::default()
                },
            );
            // Copied from this machine.
            let taken = sink
                .write_payload(PreparedPayload::File(make_file_header("taken.bin", 10)))
                .await
                .unwrap();
            assert_eq!(taken.files_failed_total, 1, "resume={resume}: {taken:?}");
            assert!(
                taken.failures[0].reason.contains(THE_NAME_IS_TAKEN),
                "{:?}",
                taken.failures
            );
            assert!(dst.join("taken.bin").is_symlink(), "the link stays");
            assert!(
                !dst.join("made-taken.bin").exists(),
                "what it names is not made"
            );
            assert!(taken.removed_incomplete().is_empty(), "{taken:?}");
            let free = sink
                .write_payload(PreparedPayload::File(make_file_header("free.bin", 10)))
                .await
                .unwrap();
            assert_eq!(free.files_failed_total, 0, "resume={resume}: {free:?}");
            assert_eq!(std::fs::read(dst.join("free.bin")).unwrap(), b"0123456789");

            // Streamed.
            let streamed = async {
                let mut record = sink
                    .begin_record(&make_file_header("streamed.bin", 10))
                    .await?;
                record.write(b"0123456789").await?;
                record.commit().await
            }
            .await;
            let said = match streamed {
                Ok(outcome) => format!("{outcome:?}"),
                Err(error) => format!("{error:#}"),
            };
            assert!(said.contains(THE_NAME_IS_TAKEN), "resume={resume}: {said}");
            assert!(dst.join("streamed.bin").is_symlink());
            assert!(!dst.join("made-streamed.bin").exists());
            let mut record = sink
                .begin_record(&make_file_header("stream_free.bin", 10))
                .await
                .expect("a free name");
            record.write(b"0123456789").await.unwrap();
            let landed = record.commit().await.unwrap();
            assert_eq!(landed.files_failed_total, 0, "{landed:?}");
            assert_eq!(
                std::fs::read(dst.join("stream_free.bin")).unwrap(),
                b"0123456789"
            );
        }
        // Without the option a creation is a creation, as it was: the
        // name is written whatever has it.
        let tmp = tempdir().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("there.bin"), b"0123456789").unwrap();
        std::fs::write(dst.join("there.bin"), b"old").unwrap();
        let sink = FsTransferSink::new(src, dst.clone(), FsSinkConfig::default());
        let written = sink
            .write_payload(PreparedPayload::File(make_file_header("there.bin", 10)))
            .await
            .unwrap();
        assert_eq!(written.files_failed_total, 0, "{written:?}");
        assert_eq!(std::fs::read(dst.join("there.bin")).unwrap(), b"0123456789");
    }

    /// cr-ecm15-1: a run that keeps what exists writes a file through
    /// what MADE its name. It made the name, let go of it, and opened the
    /// name again to write: a file another hand put there in between was
    /// truncated and written over. Now that file is whole — never
    /// written to, and not removed when this write is settled as failed —
    /// and the write says the name is taken. A name nobody takes is
    /// written as ever: its bytes and its time.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_name_made_by_a_run_that_keeps_what_exists_is_written_through_what_made_it() {
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        for resume in [false, true] {
            let tmp = tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            for name in ["taken.bin", "free.bin"] {
                std::fs::write(src.join(name), b"0123456789").unwrap();
                std::fs::set_times(
                    src.join(name),
                    std::fs::FileTimes::new()
                        .set_modified(crate::wire_metadata::system_time_of(1_600_000_000)),
                )
                .unwrap();
            }
            // Another hand, once the run has made the name: its own file,
            // moved over it.
            let theirs = tmp.path().join("theirs");
            std::fs::write(&theirs, b"somebody's file, longer").unwrap();
            let taken = dst.join("taken.bin");
            let _hooked = {
                let (theirs, at) = (theirs.clone(), taken.clone());
                AFTER_CLAIM_HOOKS.lock().unwrap().push((
                    taken.clone(),
                    Arc::new(move |_: &Path| std::fs::rename(&theirs, &at).unwrap()),
                ));
                Hooked(taken.clone())
            };
            let sink = FsTransferSink::new(
                src.clone(),
                dst.clone(),
                FsSinkConfig {
                    resume,
                    ignore_existing: true,
                    ..FsSinkConfig::default()
                },
            );
            let outcome = sink
                .write_payload(PreparedPayload::File(make_file_header("taken.bin", 10)))
                .await
                .unwrap();
            assert_eq!(
                outcome.files_failed_total, 1,
                "resume={resume}: {outcome:?}"
            );
            assert!(
                outcome.failures[0].reason.contains(THE_NAME_IS_TAKEN),
                "resume={resume}: {:?}",
                outcome.failures
            );
            assert_eq!(
                std::fs::read(&taken).unwrap(),
                b"somebody's file, longer",
                "resume={resume}: the file put there is whole"
            );

            let free = sink
                .write_payload(PreparedPayload::File(make_file_header("free.bin", 10)))
                .await
                .unwrap();
            assert_eq!(free.files_failed_total, 0, "resume={resume}: {free:?}");
            let landed = std::fs::metadata(dst.join("free.bin")).unwrap();
            assert_eq!(std::fs::read(dst.join("free.bin")).unwrap(), b"0123456789");
            assert_eq!(
                landed.modified().unwrap(),
                crate::wire_metadata::system_time_of(1_600_000_000)
            );
        }
    }

    /// cr-ecm15-1: a record that fails removes its destination only while
    /// the file IT made stands there. A stream arriving over the wire is
    /// written through one handle; a file moved over its name while it
    /// arrived was removed when the record was given up — whatever the
    /// run's options. That file is whole now, and nothing of the record's
    /// is left; a record nobody interferes with is removed as ever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_given_up_removes_only_the_file_it_made() {
        for ignore_existing in [false, true] {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            let sink = FsTransferSink::new(
                tmp.path().to_path_buf(),
                dst.clone(),
                FsSinkConfig {
                    ignore_existing,
                    ..FsSinkConfig::default()
                },
            );
            // Somebody's file, moved over the name once the record has
            // made it and written to it.
            let mut record = sink
                .begin_record(&make_file_header("taken.bin", 10))
                .await
                .expect("a free name");
            record.write(b"01234").await.unwrap();
            let theirs = tmp.path().join("theirs");
            std::fs::write(&theirs, b"somebody's file").unwrap();
            std::fs::rename(&theirs, dst.join("taken.bin")).unwrap();
            let outcome = record.abort("source: read error: injected").await.unwrap();
            assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
            assert_eq!(
                std::fs::read(dst.join("taken.bin")).unwrap(),
                b"somebody's file",
                "ignore_existing={ignore_existing}: the file put there is whole"
            );
            // cr-ecm17-2: and nothing of the record's is said to be left
            // at the name — it is not there.
            assert!(
                !outcome.failures[0]
                    .reason
                    .contains(INCOMPLETE_LEFT_IN_PLACE),
                "ignore_existing={ignore_existing}: {:?}",
                outcome.failures
            );

            // And a record nobody interferes with leaves nothing.
            let mut record = sink
                .begin_record(&make_file_header("alone.bin", 10))
                .await
                .expect("a free name");
            record.write(b"01234").await.unwrap();
            record.abort("source: read error: injected").await.unwrap();
            assert!(
                !dst.join("alone.bin").exists(),
                "ignore_existing={ignore_existing}: its own partial is removed"
            );
        }
    }

    /// cr-ecm16-2: a shard member written by a run that keeps what exists
    /// lands only while the file it made stands at its name, and gives
    /// its time and mode to that file alone. Another file moved over the
    /// name before the tail — at the seam where a tail can fail — is
    /// whole afterwards, keeps its own mode, and is not removed; the
    /// member says the name is taken. A run that keeps nothing writes its
    /// member as ever.
    #[cfg(unix)]
    #[test]
    fn a_shard_member_lands_only_where_its_own_file_stands() {
        use std::os::unix::fs::PermissionsExt;

        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
                if let Ok(mut prefixes) = METADATA_TAIL_FAULT_PREFIXES.lock() {
                    prefixes.retain(|prefix| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let member = |name: &str| crate::remote::transfer::tar_safety::ExtractedFile {
            rel: name.to_string(),
            dest_path: tmp.path().join(name),
            raw: None,
            contents: b"new".to_vec(),
            mtime: Some(crate::wire_metadata::system_time_of(1_600_000_000)),
            permissions: Some(0o600),
            size: 3,
            windows_metadata: None,
        };
        // Free: written, with its time and mode.
        assert_eq!(
            write_shard_member(
                &member("free"),
                true,
                false,
                None,
                &crate::claims::Claimer::none()
            )
            .ok(),
            Some(3)
        );
        let landed = std::fs::metadata(tmp.path().join("free")).unwrap();
        assert_eq!(landed.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            landed.modified().unwrap(),
            crate::wire_metadata::system_time_of(1_600_000_000)
        );

        // Another file moved over the name once the member has made it;
        // and the same with a tail that fails, which is the failure
        // cleanup's turn.
        for (name, tail_fails) in [("replaced", false), ("replaced-and-failed", true)] {
            let theirs = tmp.path().join(format!("theirs-{name}"));
            std::fs::write(&theirs, b"somebody's").unwrap();
            std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o644)).unwrap();
            let dest = tmp.path().join(name);
            let _hooked = {
                let (theirs, at) = (theirs.clone(), dest.clone());
                AFTER_CLAIM_HOOKS.lock().unwrap().push((
                    dest.clone(),
                    Arc::new(move |_: &Path| std::fs::rename(&theirs, &at).unwrap()),
                ));
                if tail_fails {
                    METADATA_TAIL_FAULT_PREFIXES
                        .lock()
                        .unwrap()
                        .push(dest.clone());
                }
                Hooked(dest.clone())
            };
            let failed = write_shard_member(
                &member(name),
                true,
                false,
                None,
                &crate::claims::Claimer::none(),
            )
            .expect_err("the name is taken");
            if !tail_fails {
                assert!(
                    format!("{:#}", failed.error).contains(THE_NAME_IS_TAKEN),
                    "{:#}",
                    failed.error
                );
            }
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                b"somebody's",
                "{name}: whole"
            );
            let theirs_now = std::fs::metadata(&dest).unwrap();
            assert_eq!(
                theirs_now.permissions().mode() & 0o777,
                0o644,
                "{name}: its own mode"
            );
        }
        // A run that keeps nothing: as ever.
        assert_eq!(
            write_shard_member(
                &member("plain"),
                false,
                false,
                None,
                &crate::claims::Claimer::none()
            )
            .ok(),
            Some(3)
        );
        assert_eq!(std::fs::read(tmp.path().join("plain")).unwrap(), b"new");
    }

    /// cr-ecm17-2: a record written THROUGH a link (an ordinary run: the
    /// open follows it) and given up. The link names the file the record
    /// holds; removing the name takes the link and leaves the partial,
    /// which was reported removed. It is marked through the handle — one
    /// byte longer than the source — and reported left in place, and the
    /// link stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_given_up_through_a_link_reports_its_partial_left() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("real.bin"), b"old").unwrap();
        std::os::unix::fs::symlink("real.bin", dst.join("link.bin")).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig::default(),
        );
        let mut record = sink
            .begin_record(&make_file_header("link.bin", 10))
            .await
            .expect("an ordinary run writes through the link");
        record.write(b"0123").await.unwrap();
        let outcome = record.abort("source: read error: injected").await.unwrap();
        assert!(outcome.removed_incomplete().is_empty(), "{outcome:?}");
        assert!(
            outcome.failures[0]
                .reason
                .contains(INCOMPLETE_LEFT_IN_PLACE),
            "{:?}",
            outcome.failures
        );
        assert!(dst.join("link.bin").is_symlink(), "the link stays");
        assert_eq!(
            std::fs::metadata(dst.join("real.bin")).unwrap().len(),
            11,
            "the partial is marked one byte longer than the source"
        );
    }

    /// TREE_FIDELITY slice 2: a failed write's target is removed by its name
    /// in the directory that holds it — reached beneath the root before the
    /// look that found it the write's own — never through a link. The seam
    /// exchanges that directory for a link out of the destination, where a
    /// file of the same name stands, between the look and the removal: the
    /// write's own file goes, where it was, and the one outside is untouched.
    /// Removed by its path, the file outside was removed, and the write's own
    /// left. Each way a destination reaches a place.
    #[cfg(unix)]
    #[test]
    fn a_failed_targets_removal_is_never_made_through_a_link() {
        for &(way, off) in crate::copy::EACH_WAY {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let (root, outside) = (base.join("dst"), base.join("outside"));
            std::fs::create_dir_all(root.join("d")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("f.bin"), b"theirs").unwrap();
            let dest = root.join("d/f.bin");
            let held = std::fs::File::create(&dest).unwrap();
            let within = crate::copy::Within::hold(&root);
            let _hooked = {
                let (d, saved, outside) = (root.join("d"), root.join("d.saved"), outside.clone());
                BEFORE_A_SETTLED_TARGET_IS_REMOVED.lock().unwrap().push((
                    dest.clone(),
                    Arc::new(move |_: &Path| {
                        if std::fs::symlink_metadata(&d).is_ok_and(|d| d.is_dir()) {
                            std::fs::rename(&d, &saved).unwrap();
                            std::os::unix::fs::symlink(&outside, &d).unwrap();
                        }
                    }),
                ));
                struct Unhooked(PathBuf);
                impl Drop for Unhooked {
                    fn drop(&mut self) {
                        BEFORE_A_SETTLED_TARGET_IS_REMOVED
                            .lock()
                            .unwrap()
                            .retain(|(at, _)| at != &self.0);
                    }
                }
                Unhooked(dest.clone())
            };
            let settled = settle_failed_target(
                &dest,
                Some(&within),
                Some(held),
                10,
                OnFailure::Remove,
                &crate::claims::Claimer::none(),
            );
            assert!(
                std::fs::symlink_metadata(root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{way}: the seam ran"
            );
            assert_eq!(
                std::fs::read(outside.join("f.bin")).unwrap(),
                b"theirs",
                "{way}: nothing outside is removed"
            );
            assert!(
                !root.join("d.saved/f.bin").exists(),
                "{way}: the write's own file is removed where it was: {settled:?}"
            );
            assert!(settled.removed, "{way}: {settled:?}");
        }
    }

    /// cr-ecm17-2: a cleanup whose first removal failed asks again whose
    /// file stands at the name before its second: another file moved
    /// there between the two is left whole.
    #[cfg(unix)]
    #[test]
    fn a_second_removal_is_asked_whose_file_stands_there() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|out| out.stdout == b"0\n")
        {
            eprintln!("root removes whatever the folder's mode: nothing fails first");
            return;
        }
        struct Hooked(PathBuf, PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.1, std::fs::Permissions::from_mode(0o755));
                if let Ok(mut hooks) = BEFORE_SECOND_REMOVAL_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        // Between the two removals another hand puts there somebody's
        // file — or (cr-ecm18-3) a link to the partial itself, moved aside.
        for link_to_it in [false, true] {
            let tmp = tempdir().unwrap();
            let folder = tmp.path().join("folder");
            std::fs::create_dir_all(&folder).unwrap();
            let dest = folder.join("partial");
            let held = std::fs::File::create(&dest).unwrap();
            let theirs = tmp.path().join("theirs");
            std::fs::write(&theirs, b"somebody's").unwrap();
            let aside = folder.join("aside");
            // The first removal fails: the folder may not be written to.
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
            let _hooked = {
                let (theirs, at, writable, aside) =
                    (theirs.clone(), dest.clone(), folder.clone(), aside.clone());
                BEFORE_SECOND_REMOVAL_HOOKS.lock().unwrap().push((
                    dest.clone(),
                    Arc::new(move |_: &Path| {
                        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                        if link_to_it {
                            std::fs::rename(&at, &aside).unwrap();
                            std::os::unix::fs::symlink("aside", &at).unwrap();
                        } else {
                            std::fs::rename(&theirs, &at).unwrap();
                        }
                    }),
                ));
                Hooked(dest.clone(), folder.clone())
            };
            let settled = settle_failed_target(
                &dest,
                None,
                Some(held),
                10,
                OnFailure::Remove,
                &crate::claims::Claimer::none(),
            );
            if link_to_it {
                assert!(!settled.removed, "the partial is reachable at the name");
                assert!(settled.left, "{settled:?}");
                assert!(
                    settled
                        .note
                        .as_deref()
                        .is_some_and(|note| note.contains(INCOMPLETE_LEFT_IN_PLACE)),
                    "{settled:?}"
                );
                assert!(dest.is_symlink());
            } else {
                assert!(settled.removed, "nothing of this write's is at the name");
                assert_eq!(std::fs::read(&dest).unwrap(), b"somebody's");
            }
        }
    }

    /// cr-ecm17-1, cr-ecm18-1: a record cancelled while its file is being
    /// made — after the file exists and before it is handed back — leaves
    /// nothing, in a run that keeps what exists and in one that does not.
    /// The step that made it handed the file to nobody, and an empty file
    /// stayed, which a later run keeping what exists skips as somebody's.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_cancelled_while_its_file_is_made_leaves_nothing() {
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = WHILE_A_FILE_IS_MADE_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        for ignore_existing in [false, true] {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            let name = dst.join("cancelled.bin");
            let (reached, made) = std::sync::mpsc::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = Arc::new(std::sync::Mutex::new(released));
            let _hooked = {
                let reached = std::sync::Mutex::new(reached);
                WHILE_A_FILE_IS_MADE_HOOKS.lock().unwrap().push((
                    name.clone(),
                    Arc::new(move |_: &Path| {
                        let _ = reached.lock().unwrap().send(());
                        let _ = released.lock().unwrap().recv();
                    }),
                ));
                Hooked(name.clone())
            };
            let sink = FsTransferSink::new(
                tmp.path().to_path_buf(),
                dst.clone(),
                FsSinkConfig {
                    ignore_existing,
                    ..FsSinkConfig::default()
                },
            );
            let header = make_file_header("cancelled.bin", 10);
            let made = tokio::task::spawn_blocking(move || made.recv());
            tokio::select! {
                _ = sink.begin_record(&header) => panic!("the record began before it could be cancelled"),
                _ = made => {}
            }
            assert!(
                name.exists(),
                "ignore_existing={ignore_existing}: the file was made"
            );
            // The record is cancelled; the step that made its file ends now.
            release.send(()).unwrap();
            let mut waited = 0;
            while name.exists() && waited < 200 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                waited += 1;
            }
            assert!(
                !name.exists(),
                "ignore_existing={ignore_existing}: a record cancelled there leaves nothing"
            );
        }
    }

    /// cr-ecm19-3: and one that cannot be removed — its directory closed to
    /// removals while it was being made — is left one byte longer than its
    /// source, for no comparison to take it for a copy. It was left as long
    /// as a source of no bytes: one byte, which a record of one byte is.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_cancelled_where_its_file_stays_is_left_longer_than_it() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Hooked(PathBuf, PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = WHILE_A_FILE_IS_MADE_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
                let _ = std::fs::set_permissions(&self.1, std::fs::Permissions::from_mode(0o755));
            }
        }
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        // A process that may remove from a directory closed to it proves
        // nothing here.
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
        let unbarred = std::fs::write(dst.join("probe"), b"").is_ok();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        if unbarred {
            eprintln!("skipped: this process is not barred by a directory's mode");
            return;
        }
        for size in [1u64, 10] {
            let name = dst.join(format!("cancelled-{size}.bin"));
            let (reached, made) = std::sync::mpsc::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = Arc::new(std::sync::Mutex::new(released));
            let _hooked = {
                let reached = std::sync::Mutex::new(reached);
                let dir = dst.clone();
                WHILE_A_FILE_IS_MADE_HOOKS.lock().unwrap().push((
                    name.clone(),
                    Arc::new(move |_: &Path| {
                        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
                            .unwrap();
                        let _ = reached.lock().unwrap().send(());
                        let _ = released.lock().unwrap().recv();
                    }),
                ));
                Hooked(name.clone(), dst.clone())
            };
            let sink = FsTransferSink::new(
                tmp.path().to_path_buf(),
                dst.clone(),
                FsSinkConfig::default(),
            );
            let header = make_file_header(&format!("cancelled-{size}.bin"), size);
            let made = tokio::task::spawn_blocking(move || made.recv());
            tokio::select! {
                _ = sink.begin_record(&header) => panic!("the record began before it could be cancelled"),
                _ = made => {}
            }
            release.send(()).unwrap();
            let mut waited = 0;
            while std::fs::metadata(&name).unwrap().len() == 0 && waited < 200 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                waited += 1;
            }
            drop(_hooked);
            assert_eq!(
                std::fs::metadata(&name).unwrap().len(),
                size + 1,
                "a record of {size} bytes"
            );
        }
    }

    /// cr-ecm16-2: a target settled WITHOUT its writer's handle — a record
    /// dropped while a write was still in flight cannot have it back — is
    /// removed only while the file the write noted it made stands there.
    /// Another file at the name is left whole; with nothing noted, the
    /// target is settled as it always was.
    #[cfg(unix)]
    #[test]
    fn a_target_settled_without_its_handle_is_removed_only_if_it_is_its_own() {
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("made");
        let made = std::fs::File::create(&dest).unwrap();
        let noted = made.metadata().ok().as_ref().and_then(file_identity);
        assert!(noted.is_some());
        drop(made);
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's").unwrap();
        std::fs::rename(&theirs, &dest).unwrap();
        let none = crate::claims::Claimer::none();
        let settled = settle_own_target(&dest, None, None, 10, noted, &none);
        assert!(settled.removed, "nothing of the write's is at the name");
        assert_eq!(std::fs::read(&dest).unwrap(), b"somebody's");

        // Its own file: removed.
        let own = tmp.path().join("own");
        let made = std::fs::File::create(&own).unwrap();
        let noted = made.metadata().ok().as_ref().and_then(file_identity);
        drop(made);
        assert!(settle_own_target(&own, None, None, 10, noted, &none).removed);
        assert!(!own.exists());
    }

    /// cr-ecm16-2: a record — a file streamed in — written by a run that
    /// keeps what exists counts as delivered only if what it wrote stands
    /// at its name. A file moved over the name while the record arrived
    /// was written to as if it were the record's, and the record reported
    /// delivered. Now it is whole, and the record says the name is taken.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_counts_as_delivered_only_where_its_own_file_stands() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                ignore_existing: true,
                ..FsSinkConfig::default()
            },
        );
        let mut record = sink
            .begin_record(&make_file_header("taken.bin", 10))
            .await
            .expect("a free name");
        record.write(b"01234").await.unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's file").unwrap();
        std::fs::rename(&theirs, dst.join("taken.bin")).unwrap();
        record.write(b"56789").await.unwrap();
        let said = match record.commit().await {
            Ok(outcome) => format!("{outcome:?}"),
            Err(error) => format!("{error:#}"),
        };
        assert!(said.contains(THE_NAME_IS_TAKEN), "{said}");
        assert_eq!(
            std::fs::read(dst.join("taken.bin")).unwrap(),
            b"somebody's file"
        );
    }

    /// cr-ecm19-2: and a record of ANY run. A file moved over the name
    /// while the record arrived was written to as if it were the record's
    /// — the record reported written, and a move took its source for
    /// delivered. Now it is whole, and the record says it did not land. A
    /// record written through a link standing at the name — an ordinary
    /// run's open follows it — lands as ever.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_ordinary_record_counts_as_delivered_only_where_its_file_stands() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig::default(),
        );
        let mut record = sink
            .begin_record(&make_file_header("replaced.bin", 10))
            .await
            .expect("a record");
        record.write(b"01234").await.unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's file").unwrap();
        std::fs::rename(&theirs, dst.join("replaced.bin")).unwrap();
        record.write(b"56789").await.unwrap();
        let said = match record.commit().await {
            Ok(outcome) => format!("{outcome:?}"),
            Err(error) => format!("{error:#}"),
        };
        assert!(said.contains(REPLACED_WHILE_WRITTEN), "{said}");
        assert_eq!(
            std::fs::read(dst.join("replaced.bin")).unwrap(),
            b"somebody's file"
        );

        std::fs::write(dst.join("real.bin"), b"old").unwrap();
        std::os::unix::fs::symlink("real.bin", dst.join("link.bin")).unwrap();
        let mut record = sink
            .begin_record(&make_file_header("link.bin", 10))
            .await
            .expect("an ordinary run writes through the link");
        record.write(b"0123456789").await.unwrap();
        let outcome = record.commit().await.expect("landed through the link");
        assert!(outcome.failures.is_empty(), "{outcome:?}");
        assert!(dst.join("link.bin").is_symlink());
        assert_eq!(std::fs::read(dst.join("real.bin")).unwrap(), b"0123456789");
    }

    /// cr-ecm19-2: a shard member of a run that keeps nothing lands only
    /// where its own file stands, too: one moved over its name once it is
    /// made is whole afterwards.
    #[cfg(unix)]
    #[test]
    fn an_ordinary_shard_member_lands_only_where_its_file_stands() {
        struct Hooked(PathBuf);
        impl Drop for Hooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AFTER_CLAIM_HOOKS.lock() {
                    hooks.retain(|(prefix, _)| prefix != &self.0);
                }
            }
        }
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("replaced");
        let member = crate::remote::transfer::tar_safety::ExtractedFile {
            rel: "replaced".to_string(),
            dest_path: dest.clone(),
            raw: None,
            contents: b"new".to_vec(),
            mtime: Some(crate::wire_metadata::system_time_of(1_600_000_000)),
            permissions: Some(0o600),
            size: 3,
            windows_metadata: None,
        };
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, b"somebody's").unwrap();
        let _hooked = {
            let (theirs, at) = (theirs.clone(), dest.clone());
            AFTER_CLAIM_HOOKS.lock().unwrap().push((
                dest.clone(),
                Arc::new(move |_: &Path| std::fs::rename(&theirs, &at).unwrap()),
            ));
            Hooked(dest.clone())
        };
        let failed =
            write_shard_member(&member, false, false, None, &crate::claims::Claimer::none())
                .expect_err("replaced");
        assert!(
            format!("{:#}", failed.error).contains(REPLACED_WHILE_WRITTEN),
            "{:#}",
            failed.error
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"somebody's");
    }

    /// cr-ecm14-2: a whole shard written by a run that keeps what exists:
    /// the member whose name is taken fails alone, the link there stays
    /// and what it names is not made, and the member beside it lands.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shard_written_by_a_run_that_keeps_what_exists_takes_no_taken_name() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::os::unix::fs::symlink("made", dst.join("taken.txt")).unwrap();
        let members: [(&str, &[u8]); 2] = [("taken.txt", b"new"), ("free.txt", b"new")];
        let mut builder = tar::Builder::new(Vec::new());
        for (rel, contents) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, rel, contents).unwrap();
        }
        let data = builder.into_inner().unwrap();
        let headers = members
            .iter()
            .map(|(rel, contents)| make_file_header(rel, contents.len() as u64))
            .collect();
        let sink = FsTransferSink::new(
            tmp.path().to_path_buf(),
            dst.clone(),
            FsSinkConfig {
                ignore_existing: true,
                ..FsSinkConfig::default()
            },
        );
        let outcome = sink
            .write_payload(PreparedPayload::TarShard {
                headers,
                data,
                skipped: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.failures[0].reason.contains(THE_NAME_IS_TAKEN),
            "{:?}",
            outcome.failures
        );
        assert!(dst.join("taken.txt").is_symlink() && !dst.join("made").exists());
        assert_eq!(std::fs::read(dst.join("free.txt")).unwrap(), b"new");
    }

    /// cr-ecm14-2: and a member of a shard — many small files written as
    /// one — is created the same way: its name taken, it fails and is not
    /// settled as this run's; free, it is written.
    #[cfg(unix)]
    #[test]
    fn a_shard_member_is_created_or_fails_when_what_exists_is_kept() {
        let tmp = tempdir().unwrap();
        let member = |name: &str| crate::remote::transfer::tar_safety::ExtractedFile {
            rel: name.to_string(),
            dest_path: tmp.path().join(name),
            raw: None,
            contents: b"new".to_vec(),
            mtime: None,
            permissions: None,
            size: 3,
            windows_metadata: None,
        };
        std::os::unix::fs::symlink("made", tmp.path().join("taken")).unwrap();
        std::fs::write(tmp.path().join("file"), b"old").unwrap();
        for name in ["taken", "file"] {
            let refused = write_shard_member(
                &member(name),
                true,
                false,
                None,
                &crate::claims::Claimer::none(),
            )
            .expect_err("the name is taken");
            assert!(
                format!("{:#}", refused.error).contains(THE_NAME_IS_TAKEN),
                "{name}: {:#}",
                refused.error
            );
        }
        assert!(tmp.path().join("taken").is_symlink() && !tmp.path().join("made").exists());
        assert_eq!(std::fs::read(tmp.path().join("file")).unwrap(), b"old");
        assert_eq!(
            write_shard_member(
                &member("free"),
                true,
                false,
                None,
                &crate::claims::Claimer::none()
            )
            .ok(),
            Some(3)
        );
        assert_eq!(std::fs::read(tmp.path().join("free")).unwrap(), b"new");
        // Without the option the file that is there is written over.
        assert_eq!(
            write_shard_member(
                &member("file"),
                false,
                false,
                None,
                &crate::claims::Claimer::none()
            )
            .ok(),
            Some(3)
        );
        assert_eq!(std::fs::read(tmp.path().join("file")).unwrap(), b"new");
    }

    /// cr-ecm13-3: the exact set gives a failed name that is not text by
    /// its bytes, at its place — recorded with them, or named from the
    /// manifest afterwards — and gives no list when every name is text.
    #[test]
    fn the_exact_failed_set_holds_the_bytes_of_a_name_that_is_not_text() {
        let mut outcome = SinkOutcome::default();
        outcome.record_failure("plain.txt", "write: no room");
        assert!(outcome
            .wire_failed_paths_raw(&outcome.wire_failed_paths().0)
            .is_empty());
        outcome.record_named_failure("dup\u{fffd}", Some(b"dup\xff".to_vec()), "write: no room");
        outcome.record_failure(
            EntryName::of("later\u{fffd}", Some(b"later\xfe")),
            "write: no room",
        );
        let mut merged = SinkOutcome::default();
        merged.merge_failures(&outcome);
        let (paths, truncated) = merged.wire_failed_paths();
        assert!(!truncated);
        let raw = merged.wire_failed_paths_raw(&paths);
        let by_text: std::collections::HashMap<&str, &[u8]> = paths
            .iter()
            .map(String::as_str)
            .zip(raw.iter().map(Vec::as_slice))
            .collect();
        assert_eq!(by_text.len(), 3);
        assert_eq!(by_text["plain.txt"], b"");
        assert_eq!(by_text["dup\u{fffd}"], b"dup\xff");
        assert_eq!(by_text["later\u{fffd}"], b"later\xfe");
    }

    /// cr-ecm13-3, manifest-key-display-text: a failure is the exact name
    /// it was recorded with. Bytes that are the text's own are no second
    /// form of it: the entry is the text name — and its twin of bytes, of
    /// that text, is another entry, each in the report and the exact set
    /// by its own name.
    #[test]
    fn a_failure_is_the_exact_name_it_was_recorded_with() {
        let twin = "dup\u{fffd}";
        let mut outcome = SinkOutcome::default();
        outcome.record_named_failure(
            twin,
            Some(twin.as_bytes().to_vec()),
            "refused: the manifest names it twice",
        );
        outcome.record_named_failure(twin, Some(b"dup\xff".to_vec()), "denied");
        assert_eq!(outcome.failures[0].raw_relative_path, None);
        assert_eq!(
            outcome.failures[1].raw_relative_path.as_deref(),
            Some(&b"dup\xff"[..])
        );
        let (paths, _) = outcome.wire_failed_paths();
        assert_eq!(
            outcome.wire_failed_paths_raw(&paths),
            [Vec::new(), b"dup\xff".to_vec()]
        );
        assert!(outcome.file_failed(twin));
        assert!(outcome.file_failed(&EntryName::of(twin, Some(b"dup\xff"))));
        assert!(!outcome.file_failed(&EntryName::of(twin, Some(b"dup\xfe"))));
    }

    /// cr-ecm13-4: a path kept where a copy was left is recorded as one
    /// where a copy was left — by the words every record is read for, and
    /// for a name that is not text by its own bytes.
    #[test]
    fn a_file_kept_where_a_copy_was_left_is_recorded_as_such() {
        assert!(A_FILE_WHERE_A_COPY_WAS_LEFT.contains(INCOMPLETE_LEFT_IN_PLACE));
        let mut outcome = SinkOutcome::default();
        outcome.record_failure_leaving("kept.bin", None, A_FILE_WHERE_A_COPY_WAS_LEFT, true);
        outcome.record_failure_leaving(
            "raw\u{fffd}.bin",
            Some(b"raw\xff.bin".to_vec()),
            A_FILE_WHERE_A_COPY_WAS_LEFT,
            true,
        );
        outcome.record_failure("other.bin", "source: cannot open");
        assert_eq!(outcome.wire_left_in_place().0, ["kept.bin"]);
        assert_eq!(
            outcome.wire_left_in_place_raw().0,
            [b"raw\xff.bin".to_vec()]
        );
    }

    /// A resume completion whose tail fails keeps the partial for the next
    /// run — never at the source's size, which its truncation just gave it.
    #[tokio::test]
    async fn a_resume_completion_whose_metadata_tail_fails_keeps_an_unfinished_partial() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("r.bin"), b"0123456789X").unwrap();
        let _fault = TailFaultGuard::install(&dst);
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 1_700_000_000,
                permissions: 0o644,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(std::fs::metadata(dst.join("r.bin")).unwrap().len(), 11);
    }

    /// Blocks patch a resume partial in place, so a same-size file whose
    /// patch is interrupted kept the source's size at the write time and
    /// passed for finished. Held one byte longer from the first block
    /// until the completion truncates it.
    #[tokio::test]
    async fn a_resume_partial_is_held_off_the_source_size_until_it_completes() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("r.bin"), b"0123456789").unwrap();
        let sink =
            FsTransferSink::new(tmp.path().join("src"), dst.clone(), FsSinkConfig::default());
        let len = || std::fs::metadata(dst.join("r.bin")).unwrap().len();
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        assert_eq!(len(), 11, "held before the first block");
        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("r.bin".to_string()),
            offset: 0,
            bytes: b"ABCDE".to_vec(),
        })
        .await
        .unwrap();
        sink.hold_resume_partial(&EntryName::from("r.bin"), 10)
            .await
            .unwrap();
        assert_eq!(len(), 11, "still held mid-record (idempotent)");
        let outcome = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("r.bin".to_string()),
                total_size: 10,
                mtime_seconds: 1_700_000_000,
                permissions: 0o644,
                windows_metadata: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 0, "{outcome:?}");
        assert_eq!(std::fs::read(dst.join("r.bin")).unwrap(), b"ABCDE56789");
    }

    /// When something else keeps the failed target from being removed,
    /// it is left one byte longer than the source through the write's own
    /// handle, and the reason says an incomplete copy stayed. A read-only
    /// directory stands in for the holder (Windows: a handle without
    /// delete sharing).
    #[cfg(unix)]
    #[test]
    fn a_target_that_cannot_be_removed_is_left_one_byte_longer() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("locked");
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("a.bin");
        std::fs::write(&dst, b"12345").unwrap();
        let handle = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root unlinks through a read-only directory; nothing to prove there.
        let probe = dir.join("probe");
        let privileged = std::fs::write(&probe, b"").is_ok();
        let note = (!privileged).then(|| {
            settle_failed_target(
                &dst,
                None,
                Some(handle),
                5,
                OnFailure::Remove,
                &crate::claims::Claimer::none(),
            )
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let Some(note) = note else {
            eprintln!("skipped: privileged user unlinks through a read-only directory");
            return;
        };
        assert!(!note.removed, "the target stayed");
        assert!(note.left, "the target stayed, and its flag says so");
        let note = note.note.expect("the target stayed, so the reason says so");
        assert!(note.contains(INCOMPLETE_LEFT_IN_PLACE), "{note}");
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), 6);
    }

    /// 2026-10-07 defect (a): a destination the copy cannot open is not
    /// this copy's. A file the user may not write is kept, untouched —
    /// before the fix the cleanup deleted it without writing a byte.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_destination_the_copy_cannot_open_is_left_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), b"new content").unwrap();
        std::fs::write(dst.join("a.bin"), b"the user's file").unwrap();
        std::fs::set_permissions(dst.join("a.bin"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        if std::fs::OpenOptions::new()
            .write(true)
            .open(dst.join("a.bin"))
            .is_ok()
        {
            eprintln!("skipped: a privileged user writes through mode 444");
            return;
        }
        let outcome = local_sink(&src, &dst)
            .write_payload(PreparedPayload::File(make_file_header("a.bin", 11)))
            .await
            .unwrap();
        std::fs::set_permissions(dst.join("a.bin"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert_eq!(
            std::fs::read(dst.join("a.bin")).unwrap(),
            b"the user's file",
            "the user's file is kept"
        );
        assert!(outcome.removed_incomplete().is_empty());
    }

    /// 2026-10-07 defect (a): a folder in the way is reported as the
    /// failure it is — never as this run's incomplete copy.
    #[tokio::test]
    async fn a_folder_in_the_way_is_not_reported_as_a_leftover() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(dst.join("a.bin")).unwrap();
        std::fs::write(dst.join("a.bin/inner.txt"), b"kept").unwrap();
        std::fs::write(src.join("a.bin"), b"new content").unwrap();
        let outcome = local_sink(&src, &dst)
            .write_payload(PreparedPayload::File(make_file_header("a.bin", 11)))
            .await
            .unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            !outcome.failures[0]
                .reason
                .contains(INCOMPLETE_LEFT_IN_PLACE),
            "{:?}",
            outcome.failures
        );
        assert_eq!(std::fs::read(dst.join("a.bin/inner.txt")).unwrap(), b"kept");
    }
}

/// resume-push-cut-leaves-no-partial: a wire write of a `--resume` session
/// keeps what it wrote when it ends early, marked unfinished — one byte
/// longer than its source — on every way it can end early, as the local
/// route keeps a resume's partial; without `--resume`, or under
/// `--ignore-existing`, it still removes what it made. The writer is the
/// one every wire destination uses for a file it makes — the daemon's of a
/// push, the command's of a pull, either carrier.
#[cfg(test)]
mod resume_cut_tests {
    use super::*;
    use tempfile::tempdir;

    const SIZE: u64 = 1 << 20;

    fn header() -> FileHeader {
        FileHeader {
            relative_path: "big.bin".into(),
            size: SIZE,
            permissions: 0o644,
            ..FileHeader::default()
        }
    }

    fn sink(dst: &std::path::Path, resume: bool, ignore_existing: bool) -> FsTransferSink {
        FsTransferSink::new(
            dst.join("..").join("src"),
            dst.to_path_buf(),
            FsSinkConfig {
                resume,
                ignore_existing,
                ..FsSinkConfig::default()
            },
        )
    }

    fn half() -> Vec<u8> {
        (0..SIZE as usize / 2).map(|i| (i % 251) as u8).collect()
    }

    /// The record's writer is dropped in mid-file — its session cancelled,
    /// its connection lost, its stall limit crossed: under `--resume` the
    /// half it wrote stays, the file one byte longer than its source. It
    /// was removed, and the next `--resume` sent the whole file again.
    #[tokio::test]
    async fn a_resumed_write_ended_early_keeps_its_partial_marked_unfinished() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = sink(&dst, true, false);
        let mut writer = sink.begin_record(&header()).await.unwrap();
        writer.write(&half()).await.unwrap();
        drop(writer);
        let left = the_partial_once_its_write_lands(&dst).await;
        assert_eq!(left.len() as u64, SIZE + 1, "marked unfinished");
        assert_eq!(&left[..half().len()], &half()[..], "what it wrote");
    }

    /// ci-win-resume-partial: the same where the system says no file's
    /// identity, as Windows says none (a seam holds this system to it): the
    /// record is dropped with its last write in flight, so its own handle
    /// cannot be had back, and the name cannot be shown to hold the file it
    /// made — the partial is marked through the second handle the write
    /// holds to that file. It was left as the write left it, half the
    /// source's length and unmarked (Windows CI, run 46295765580).
    #[tokio::test]
    async fn a_resumed_write_ended_early_is_marked_where_no_file_has_an_identity() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        NO_FILE_IDENTITY_BENEATH.lock().unwrap().push(dst.clone());
        let sink = sink(&dst, true, false);
        let mut writer = sink.begin_record(&header()).await.unwrap();
        writer.write(&half()).await.unwrap();
        drop(writer);
        NO_FILE_IDENTITY_BENEATH
            .lock()
            .unwrap()
            .retain(|prefix| prefix != &dst);
        let left = the_partial_once_its_write_lands(&dst).await;
        assert_eq!(left.len() as u64, SIZE + 1, "marked unfinished");
        assert_eq!(&left[..half().len()], &half()[..], "what it wrote");
    }

    /// What stands at the partial's name once the write its handle still had
    /// in flight has landed, as it lands on its own — or after five seconds,
    /// whatever stands there then. A file not written yet is waited for: on
    /// Windows the first look found it empty (the write was still in flight).
    async fn the_partial_once_its_write_lands(dst: &std::path::Path) -> Vec<u8> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let left = std::fs::read(dst.join("big.bin")).expect("the partial stays");
            if left.get(..half().len()) == Some(&half()[..]) || std::time::Instant::now() > deadline
            {
                return left;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The source fails the file in mid-record (its read failed): under
    /// `--resume` the partial stays, marked, and the failure says so by its
    /// flag — the file is reported left in place, for the next run.
    #[tokio::test]
    async fn a_resumed_write_the_source_failed_keeps_its_partial_and_says_so() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let sink = sink(&dst, true, false);
        let mut writer = sink.begin_record(&header()).await.unwrap();
        writer.write(&half()).await.unwrap();
        let outcome = writer.abort("source: read error").await.unwrap();
        assert_eq!(outcome.files_failed_total, 1, "{outcome:?}");
        assert!(
            outcome.left_in_place.contains(b"big.bin".as_slice()),
            "{outcome:?}"
        );
        assert!(!outcome.removed_incomplete().contains(b"big.bin".as_slice()));
        assert_eq!(
            std::fs::metadata(dst.join("big.bin")).unwrap().len(),
            SIZE + 1
        );
    }

    /// The write's metadata tail fails after its last byte: under
    /// `--resume` the partial stays marked, as a resumed record's does
    /// (cr-win-1); without, it is removed, as before.
    #[tokio::test]
    async fn a_resumed_write_whose_tail_fails_keeps_its_partial_marked() {
        for resume in [true, false] {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            METADATA_TAIL_FAULT_PREFIXES
                .lock()
                .unwrap()
                .push(dst.clone());
            let sink = sink(&dst, resume, false);
            let mut writer = sink.begin_record(&header()).await.unwrap();
            writer.write(&half()).await.unwrap();
            writer.write(&half()).await.unwrap();
            let outcome = writer.commit().await.unwrap();
            METADATA_TAIL_FAULT_PREFIXES
                .lock()
                .unwrap()
                .retain(|p| p != &dst);
            assert_eq!(
                outcome.files_failed_total, 1,
                "resume {resume}: {outcome:?}"
            );
            let left = std::fs::metadata(dst.join("big.bin")).ok().map(|m| m.len());
            if resume {
                assert_eq!(left, Some(SIZE + 1), "kept, marked");
                assert!(
                    outcome.left_in_place.contains(b"big.bin".as_slice()),
                    "{outcome:?}"
                );
            } else {
                assert_eq!(left, None, "removed");
            }
        }
    }

    /// Without `--resume` nothing changes: a write ended early removes what
    /// it made. Nor under `--ignore-existing`, `--resume` or not
    /// (D-2026-11-27-4 (7)): a retry starts that file again.
    #[tokio::test]
    async fn without_resume_or_under_ignore_existing_a_write_ended_early_removes_what_it_made() {
        for (resume, ignore_existing) in [(false, false), (true, true), (false, true)] {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            let sink = sink(&dst, resume, ignore_existing);
            let mut writer = sink.begin_record(&header()).await.unwrap();
            writer.write(&half()).await.unwrap();
            drop(writer);
            assert!(
                !dst.join("big.bin").exists(),
                "resume {resume}, ignore_existing {ignore_existing}: removed"
            );
            let mut writer = sink.begin_record(&header()).await.unwrap();
            writer.write(&half()).await.unwrap();
            let outcome = writer.abort("source: read error").await.unwrap();
            assert!(!dst.join("big.bin").exists());
            assert!(outcome.removed_incomplete().contains(b"big.bin".as_slice()));
        }
    }

    /// A file put at the name while the write was under way is somebody's:
    /// a resumed write ended early — dropped, or failed by its source —
    /// leaves it exactly as it is, and says nothing of its own was left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resumed_write_ended_early_leaves_a_file_put_at_its_name_alone() {
        for failed_by_the_source in [false, true] {
            let tmp = tempdir().unwrap();
            let dst = tmp.path().join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            let sink = sink(&dst, true, false);
            let mut writer = sink.begin_record(&header()).await.unwrap();
            writer.write(&half()).await.unwrap();
            std::fs::write(dst.join("theirs"), b"somebody's").unwrap();
            std::fs::rename(dst.join("theirs"), dst.join("big.bin")).unwrap();
            if failed_by_the_source {
                let outcome = writer.abort("source: read error").await.unwrap();
                assert!(
                    !outcome.left_in_place.contains(b"big.bin".as_slice()),
                    "{outcome:?}"
                );
            } else {
                drop(writer);
            }
            assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), b"somebody's");
        }
    }

    /// A kept partial whose handle is gone is marked beneath the root its
    /// sink holds, never through a path looked up again (TREE_FIDELITY slice
    /// 2): the directory on its way exchanged for a link out, between the
    /// look that found it the write's own and the open that marks it, marks
    /// nothing outside. Each way a destination reaches a place.
    #[cfg(unix)]
    #[test]
    fn a_kept_partial_is_marked_beneath_its_held_root_never_through_a_link() {
        for &(way, off) in crate::copy::EACH_WAY {
            let dir = tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let (root, outside) = (base.join("dst"), base.join("outside"));
            std::fs::create_dir_all(root.join("d")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("f.bin"), b"theirs").unwrap();
            let dest = root.join("d/f.bin");
            std::fs::write(&dest, b"half").unwrap();
            let made = identity_at(&dest);
            let within = crate::copy::Within::hold(&root);
            let (d, saved, out) = (root.join("d"), root.join("d.saved"), outside.clone());
            BEFORE_A_SETTLED_TARGET_IS_MARKED.lock().unwrap().push((
                dest.clone(),
                Arc::new(move |_: &Path| {
                    if std::fs::symlink_metadata(&d).is_ok_and(|d| d.is_dir()) {
                        std::fs::rename(&d, &saved).unwrap();
                        std::os::unix::fs::symlink(&out, &d).unwrap();
                    }
                }),
            ));
            let settled = keep_own_partial(&dest, Some(&within), None, 10, made);
            BEFORE_A_SETTLED_TARGET_IS_MARKED
                .lock()
                .unwrap()
                .retain(|(at, _)| at != &dest);
            assert!(
                std::fs::symlink_metadata(root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{way}: the seam ran"
            );
            assert_eq!(
                std::fs::read(outside.join("f.bin")).unwrap(),
                b"theirs",
                "{way}: nothing outside is marked: {settled:?}"
            );
            assert_eq!(
                std::fs::read(root.join("d.saved/f.bin")).unwrap(),
                b"half",
                "{way}: the write's own file is as it was"
            );
        }
    }

    /// manifest-key-display-text: two names that show as one text are two
    /// entries, and each write of a `--resume` session that ends early keeps
    /// ITS OWN partial — its own bytes, marked unfinished — and its failure
    /// is reported left in place by its own exact name, never by the text
    /// or its twin's: one dropped (its session cut), one failed by its
    /// source, two whose tail fails. Linux, where a name is bytes.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn two_names_of_one_text_each_keep_their_own_partial() {
        use std::os::unix::ffi::OsStrExt as _;
        let twin = |byte: u8| FileHeader {
            relative_path: "x\u{FFFD}".into(),
            raw_relative_path: Some(vec![b'x', byte]),
            size: SIZE,
            permissions: 0o644,
            ..FileHeader::default()
        };
        let at =
            |dst: &std::path::Path, byte: u8| dst.join(std::ffi::OsStr::from_bytes(&[b'x', byte]));
        let half_of = |fill: u8| vec![fill; SIZE as usize / 2];
        // Wait out a write the file's handle still had in flight.
        async fn settled(path: &std::path::Path, prefix: &[u8]) -> Vec<u8> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let held = std::fs::read(path).expect("the partial stays");
                if held[..prefix.len()] == *prefix || std::time::Instant::now() > deadline {
                    return held;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let first = sink(&dst, true, false);
        let (a, b) = (twin(0x80), twin(0x81));
        let mut wa = first.begin_record(&a).await.unwrap();
        let mut wb = first.begin_record(&b).await.unwrap();
        wa.write(&half_of(0xAA)).await.unwrap();
        wb.write(&half_of(0xBB)).await.unwrap();
        drop(wa);
        let outcome = wb.abort("source: read error").await.unwrap();
        for (byte, fill) in [(0x80, 0xAA), (0x81, 0xBB)] {
            let held = settled(&at(&dst, byte), &half_of(fill)).await;
            assert_eq!(
                held.len() as u64,
                SIZE + 1,
                "x{byte:02x}: marked unfinished"
            );
            assert_eq!(
                &held[..SIZE as usize / 2],
                &half_of(fill)[..],
                "x{byte:02x}: its own bytes"
            );
        }
        assert!(outcome.left_in_place_holds(&b), "{outcome:?}");
        assert!(!outcome.left_in_place_holds(&a), "{outcome:?}");
        assert!(!outcome.left_in_place_holds("x\u{FFFD}"), "{outcome:?}");

        // Their tails fail: each says left, by its own exact name.
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst.clone());
        let second = sink(&dst, true, false);
        let mut outcomes = Vec::new();
        for (header, fill) in [(&a, 0xAA), (&b, 0xBB)] {
            let mut writer = second.begin_record(header).await.unwrap();
            writer.write(&half_of(fill)).await.unwrap();
            writer.write(&half_of(fill)).await.unwrap();
            outcomes.push(writer.commit().await.unwrap());
        }
        METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .retain(|p| p != &dst);
        for (outcome, (mine, theirs)) in outcomes.iter().zip([(&a, &b), (&b, &a)]) {
            assert!(outcome.left_in_place_holds(mine), "{outcome:?}");
            assert!(!outcome.left_in_place_holds(theirs), "{outcome:?}");
        }
        for byte in [0x80, 0x81] {
            assert_eq!(
                std::fs::metadata(at(&dst, byte)).unwrap().len(),
                SIZE + 1,
                "x{byte:02x}: kept, marked"
            );
        }
    }
}

/// TREE_FIDELITY D5 (slice 5): a link is made in the directory that holds
/// it, held beneath the destination's root — never by a path resolved again,
/// never looking at where it leads; a filesystem that makes no links is
/// asked once a run.
#[cfg(all(test, target_os = "linux"))]
mod link_making_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    fn a_link(name: &[u8], target: &[u8]) -> crate::link::LinkToMake {
        let (text, raw) = match std::str::from_utf8(name) {
            Ok(text) => (text.to_string(), None),
            Err(_) => (
                String::from_utf8_lossy(name).into_owned(),
                Some(name.to_vec()),
            ),
        };
        crate::link::LinkToMake::new(crate::link::header(
            text,
            raw,
            target.to_vec(),
            crate::generated::LinkPointsTo::NotKnown,
        ))
    }

    /// The link `name` to make over what stands at `at` now, as a comparison
    /// would have found it.
    fn a_link_over(name: &str, target: &[u8], at: &Path) -> crate::link::LinkToMake {
        use std::os::unix::fs::MetadataExt as _;
        let found = std::fs::symlink_metadata(at).unwrap();
        crate::link::LinkToMake {
            replacing: Some(crate::link::Replaced {
                identity: (found.dev(), found.ino()),
                link: found.file_type().is_symlink(),
            }),
            ..a_link(name.as_bytes(), target)
        }
    }

    fn claiming_sink(
        base: &Path,
        dst: &Path,
    ) -> (FsTransferSink, Arc<crate::claims::DestinationClaims>) {
        let claims = Arc::new(crate::claims::DestinationClaims::new());
        let sink = FsTransferSink::new(
            base.join("src"),
            dst.to_path_buf(),
            FsSinkConfig {
                claims: Some(Arc::clone(&claims)),
                ..FsSinkConfig::default()
            },
        );
        (sink, claims)
    }

    /// TREE_FIDELITY D7, D8: a link replaces what its comparison found at its
    /// name — a link holding another target, a file — and nothing else: what
    /// stands there since, another file, is left and the link fails; what
    /// went since leaves the name empty and the link is made; a file this run
    /// vouched for under another source name is that clash, untouched. Each
    /// link made is claimed by what it is under its own name. Each way.
    #[tokio::test]
    async fn a_link_replaces_only_what_its_comparison_found_and_claims_what_it_made() {
        use std::os::unix::fs::MetadataExt as _;
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let dst = base.join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(dst.join("file"), b"was a file").unwrap();
            std::os::unix::fs::symlink("old", dst.join("link")).unwrap();
            std::fs::write(dst.join("since"), b"compared").unwrap();
            std::fs::write(dst.join("gone"), b"compared").unwrap();
            std::fs::write(dst.join("theirs"), b"another name's").unwrap();
            // Come since the comparison found nothing: another name's.
            std::fs::write(dst.join("taken"), b"another name's too").unwrap();
            let (sink, claims) = claiming_sink(&base, &dst);
            let taken = std::fs::symlink_metadata(dst.join("taken")).unwrap();
            claims
                .claim(
                    Some((taken.dev(), taken.ino())),
                    &EntryName::of("TAKEN", None),
                )
                .unwrap();
            let links = vec![
                a_link_over("file", b"new-1", &dst.join("file")),
                a_link_over("link", b"new-2", &dst.join("link")),
                a_link_over("since", b"new-3", &dst.join("since")),
                a_link_over("gone", b"new-4", &dst.join("gone")),
                a_link_over("theirs", b"new-5", &dst.join("theirs")),
                a_link(b"taken", b"new-6"),
            ];
            // What stands at `since` is another file now; `gone` has gone;
            // `theirs` is vouched for under another name.
            std::fs::rename(dst.join("since"), base.join("aside")).unwrap();
            std::fs::write(dst.join("since"), b"come since").unwrap();
            std::fs::remove_file(dst.join("gone")).unwrap();
            let theirs = std::fs::symlink_metadata(dst.join("theirs")).unwrap();
            let other = EntryName::of("THEIRS", None);
            claims
                .claim(Some((theirs.dev(), theirs.ino())), &other)
                .unwrap();
            let outcome = sink.make_links(links).await.unwrap();
            assert_eq!(held(&dst.join("file")), b"new-1", "{way}: {outcome:?}");
            assert_eq!(held(&dst.join("link")), b"new-2", "{way}");
            assert_eq!(held(&dst.join("gone")), b"new-4", "{way}");
            assert_eq!(std::fs::read(dst.join("since")).unwrap(), b"come since");
            assert_eq!(
                std::fs::read(dst.join("theirs")).unwrap(),
                b"another name's"
            );
            assert_eq!(sink.links_made(), 3, "{way}: {outcome:?}");
            assert_eq!(outcome.files_failed_total, 3, "{way}: {outcome:?}");
            let since = failure_of(&outcome, "since");
            assert_eq!(since.entry_kind, crate::generated::ManifestEntryKind::Link);
            let clash = failure_of(&outcome, "theirs");
            assert_eq!(clash.entry_kind, crate::generated::ManifestEntryKind::Link);
            assert_eq!(clash.same_file_as, Some(other.clone()), "{way}");
            let taken = failure_of(&outcome, "taken");
            assert_eq!(
                taken.same_file_as,
                Some(EntryName::of("TAKEN", None)),
                "{way}"
            );
            assert_eq!(
                std::fs::read(dst.join("taken")).unwrap(),
                b"another name's too"
            );
            for made in ["file", "link", "gone"] {
                let found = std::fs::symlink_metadata(dst.join(made)).unwrap();
                assert_eq!(
                    claims.holder((found.dev(), found.ino())),
                    Some(EntryName::of(made, None)),
                    "{way}: {made} claimed under its own name"
                );
            }
        }
    }

    /// TREE_FIDELITY D5 (no staging): a replacement cut between its two steps
    /// — what stood at the name removed, the link's making refused — fails
    /// the link, said as what happened, and leaves the name empty; the next
    /// run's link is made there.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_replacement_cut_between_removal_and_making_leaves_the_name_empty_for_the_next_run() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let dst = base.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("cut"), b"a file the source has as a link").unwrap();
        let (sink, _claims) = claiming_sink(&base, &dst);
        let links = vec![a_link_over("cut", b"to", &dst.join("cut"))];
        let outcome = {
            let _refused = crate::copy::LinkMakingRefused::new("cut", libc::EIO);
            sink.make_links(links).await.unwrap()
        };
        let cut = failure_of(&outcome, "cut");
        assert_eq!(cut.entry_kind, crate::generated::ManifestEntryKind::Link);
        assert_eq!(cut.link_failure, crate::generated::LinkFailure::None);
        assert!(cut.reason.contains("the name is empty"), "{}", cut.reason);
        assert!(
            std::fs::symlink_metadata(dst.join("cut")).is_err(),
            "the name is empty"
        );
        assert_eq!(sink.links_made(), 0);
        let (next, _) = claiming_sink(&base, &dst);
        let mended = next.make_links(vec![a_link(b"cut", b"to")]).await.unwrap();
        assert_eq!(mended.files_failed_total, 0, "{mended:?}");
        assert_eq!(held(&dst.join("cut")), b"to");
    }

    /// Three files standing at three links' names, and the files' names, on a
    /// destination whose filesystem makes no links (each making refused with
    /// `EPERM`, as FAT's are).
    #[cfg(target_os = "linux")]
    fn three_files_at_links_names(dst: &Path, prefix: &str) -> Vec<crate::link::LinkToMake> {
        (1..=3)
            .map(|at| {
                let name = format!("{prefix}{at}");
                std::fs::write(dst.join(&name), name.as_bytes()).unwrap();
                a_link_over(&name, b"to", &dst.join(&name))
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn files_left(dst: &Path, prefix: &str) -> usize {
        (1..=3)
            .map(|at| format!("{prefix}{at}"))
            .filter(|name| std::fs::read(dst.join(name)).is_ok_and(|held| held == name.as_bytes()))
            .count()
    }

    /// tf-5a mend 2: on a filesystem the run cannot tell makes no links, the
    /// first file a link replaces is removed and the making refused — said as
    /// what happened — and no other is touched: exactly one removed. Before,
    /// every one was.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_a_filesystem_not_known_to_make_none_at_most_one_file_is_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let dst = base.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let links = three_files_at_links_names(&dst, "un");
        let (sink, claims) = claiming_sink(&base, &dst);
        let (outcome, asked) = {
            let refused = crate::copy::LinkMakingRefused::new("un", libc::EPERM);
            let outcome = sink.make_links(links).await.unwrap();
            (outcome, refused.asked())
        };
        assert_eq!(
            files_left(&dst, "un"),
            2,
            "exactly one removed: {outcome:?}"
        );
        assert_eq!(asked, 1, "the filesystem asked once, by the first");
        assert_eq!(outcome.files_failed_total, 3, "{outcome:?}");
        let removed = outcome
            .failures
            .iter()
            .filter(|failure| failure.reason.contains("was removed"))
            .count();
        assert_eq!(removed, 1, "the one removed is said so: {outcome:?}");
        for failure in &outcome.failures {
            assert_eq!(
                failure.link_failure,
                crate::generated::LinkFailure::NotOnThisFilesystem,
                "{outcome:?}"
            );
        }
        assert!(claims.refuses_links(), "the run knows it");
        // The run's retry pass: a sink of its own, the run's claims — it
        // removes none of the two left, and asks no making.
        let retry = FsTransferSink::new(
            base.join("src"),
            dst.clone(),
            FsSinkConfig {
                claims: Some(Arc::clone(&claims)),
                ..FsSinkConfig::default()
            },
        );
        let again: Vec<_> = (1..=3)
            .map(|at| format!("un{at}"))
            .filter(|name| dst.join(name).is_file())
            .map(|name| a_link_over(&name, b"to", &dst.join(&name)))
            .collect();
        let refused = crate::copy::LinkMakingRefused::new("un", libc::EPERM);
        let outcome = retry.make_links(again).await.unwrap();
        assert_eq!(
            files_left(&dst, "un"),
            2,
            "the retry removes none: {outcome:?}"
        );
        assert_eq!(refused.asked(), 0);
    }

    /// While it lives, the filesystem of everything beneath `under` says it is
    /// `magic` ([`crate::copy::FILESYSTEM_SAYS`]), and counts how often it
    /// was asked.
    #[cfg(target_os = "linux")]
    struct FilesystemSays(PathBuf);

    #[cfg(target_os = "linux")]
    impl FilesystemSays {
        fn new(under: &Path, magic: i64) -> Self {
            crate::copy::FILESYSTEM_SAYS
                .lock()
                .unwrap()
                .push((under.to_path_buf(), magic, 0));
            Self(under.to_path_buf())
        }

        fn asked(&self) -> usize {
            crate::copy::FILESYSTEM_SAYS
                .lock()
                .unwrap()
                .iter()
                .find(|(under, _, _)| under == &self.0)
                .map_or(0, |(_, _, asked)| *asked)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FilesystemSays {
        fn drop(&mut self) {
            if let Ok(mut says) = crate::copy::FILESYSTEM_SAYS.lock() {
                says.retain(|(under, _, _)| under != &self.0);
            }
        }
    }

    /// tf-5a mends 2, 3: on FAT and on exFAT, by the filesystem's own number,
    /// three files standing at three links' names are none of them removed:
    /// the filesystem is asked before each would be — three times — each
    /// link fails as one this filesystem does not make, and none is asked to
    /// be made. A retry pass of the run asks again, and removes nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_fat_and_exfat_no_file_is_removed_for_a_link() {
        for magic in [0x4d44_i64, 0x2011_BAB0] {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let dst = base.join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            let says = FilesystemSays::new(&dst, magic);
            let refused = crate::copy::LinkMakingRefused::new("vf", libc::EPERM);
            let (sink, claims) = claiming_sink(&base, &dst);
            let outcome = sink
                .make_links(three_files_at_links_names(&dst, "vf"))
                .await
                .unwrap();
            assert_eq!(
                files_left(&dst, "vf"),
                3,
                "{magic:#x}: none removed: {outcome:?}"
            );
            assert_eq!(says.asked(), 3, "{magic:#x}: asked before each");
            assert_eq!(refused.asked(), 0, "{magic:#x}: no link asked to be made");
            assert_eq!(outcome.files_failed_total, 3, "{outcome:?}");
            for failure in &outcome.failures {
                assert_eq!(
                    failure.link_failure,
                    crate::generated::LinkFailure::NotOnThisFilesystem,
                    "{outcome:?}"
                );
            }
            // The run's retry pass: a sink of its own, the run's claims.
            let retry = FsTransferSink::new(
                base.join("src"),
                dst.clone(),
                FsSinkConfig {
                    claims: Some(Arc::clone(&claims)),
                    ..FsSinkConfig::default()
                },
            );
            let again = retry
                .make_links(three_files_at_links_names(&dst, "vf"))
                .await
                .unwrap();
            assert_eq!(
                files_left(&dst, "vf"),
                3,
                "{magic:#x}: the retry removes none"
            );
            assert_eq!(again.files_failed_total, 3, "{again:?}");
            assert_eq!(says.asked(), 6, "{magic:#x}: and asks again");
            assert_eq!(refused.asked(), 0);
        }
    }

    /// tf-5a mend 2 (the order): with a fourth link whose name is empty at
    /// the destination, that one is made first — refused there, where
    /// nothing stands — and no file is removed, on any filesystem.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_link_at_an_empty_name_is_made_first_and_no_file_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let dst = base.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let mut links = three_files_at_links_names(&dst, "ord");
        links.push(a_link(b"ord4", b"to"));
        let refused = crate::copy::LinkMakingRefused::new("ord", libc::EPERM);
        let (sink, _claims) = claiming_sink(&base, &dst);
        let outcome = sink.make_links(links).await.unwrap();
        assert_eq!(files_left(&dst, "ord"), 3, "none removed: {outcome:?}");
        assert_eq!(refused.asked(), 1, "asked once, at the empty name");
        assert_eq!(outcome.files_failed_total, 4, "{outcome:?}");
    }

    /// tf-5a mend 3: two filesystems in one destination — a FAT one mounted
    /// at `card`, beside `disk`, which makes links. A link made first in
    /// `disk`, one found standing there and replaced, then files at links'
    /// names in both: each file in `card` stands, failed as a link that
    /// filesystem does not make, and each in `disk` is replaced. What the run
    /// learned of `disk` says nothing of `card`: each directory's filesystem
    /// is asked before a file in it is removed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn two_filesystems_in_one_destination_are_each_asked_of_their_own() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let dst = base.join("dst");
        let (card, disk) = (dst.join("card"), dst.join("disk"));
        std::fs::create_dir_all(&card).unwrap();
        std::fs::create_dir_all(&disk).unwrap();
        let says = FilesystemSays::new(&card, 0x4d44);
        std::os::unix::fs::symlink("old", disk.join("tf2-standing")).unwrap();
        let mut links = Vec::new();
        // The card's files come first among the files, so that a refusal
        // taken for the run would leave the disk's unreplaced.
        for at in 1..=3 {
            let name = format!("card/tf2-{at}");
            std::fs::write(dst.join(&name), name.as_bytes()).unwrap();
            links.push(a_link_over(&name, b"to", &dst.join(&name)));
        }
        for at in 1..=3 {
            let name = format!("disk/tf2-{at}");
            std::fs::write(dst.join(&name), name.as_bytes()).unwrap();
            links.push(a_link_over(&name, b"to", &dst.join(&name)));
        }
        links.push(a_link_over(
            "disk/tf2-standing",
            b"new",
            &disk.join("tf2-standing"),
        ));
        links.push(a_link(b"disk/tf2-made", b"made"));
        let (sink, _claims) = claiming_sink(&base, &dst);
        let outcome = sink.make_links(links).await.unwrap();
        for at in 1..=3 {
            let name = format!("card/tf2-{at}");
            assert_eq!(
                std::fs::read(dst.join(&name)).unwrap(),
                name.as_bytes(),
                "{name} stands: {outcome:?}"
            );
            assert_eq!(held(&disk.join(format!("tf2-{at}"))), b"to", "{outcome:?}");
        }
        assert_eq!(held(&disk.join("tf2-standing")), b"new");
        assert_eq!(held(&disk.join("tf2-made")), b"made");
        assert_eq!(says.asked(), 3, "the card asked before each of its files");
        assert_eq!(outcome.files_failed_total, 3, "{outcome:?}");
        for failure in &outcome.failures {
            assert!(failure.relative_path.starts_with("card/"), "{outcome:?}");
            assert_eq!(
                failure.link_failure,
                crate::generated::LinkFailure::NotOnThisFilesystem,
                "{outcome:?}"
            );
        }
    }

    /// TREE_FIDELITY D5, D7: the directory of a file a link replaces
    /// exchanged for a link out of the destination after it was held: what is
    /// removed and made is in the directory held — moved aside, still the
    /// destination's — and what the link at its name leads to is untouched.
    /// By its path, the file outside was removed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_replacement_is_made_in_the_directory_held_whatever_takes_its_name_meanwhile() {
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let (dst, outside) = (base.join("dst"), base.join("outside"));
            std::fs::create_dir_all(dst.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(dst.join("sub/f"), b"to be replaced").unwrap();
            std::fs::write(outside.join("f"), b"precious").unwrap();
            let link = a_link_over("sub/f", b"to", &dst.join("sub/f"));
            let (at, aside, to) = (dst.join("sub"), dst.join("sub.saved"), outside.clone());
            let hooked = dst.join("sub");
            let once = std::sync::Once::new();
            crate::copy::BEFORE_A_LINK_IS_MADE.lock().unwrap().push((
                hooked.clone(),
                Arc::new(move |_: &Path| {
                    once.call_once(|| {
                        std::fs::rename(&at, &aside).expect("move the directory aside");
                        std::os::unix::fs::symlink(&to, &at).expect("a link in its place");
                    });
                }),
            ));
            let (sink, _claims) = claiming_sink(&base, &dst);
            let outcome = sink.make_links(vec![link]).await;
            crate::copy::BEFORE_A_LINK_IS_MADE
                .lock()
                .unwrap()
                .retain(|(under, _)| under != &hooked);
            let outcome = outcome.unwrap();
            assert_eq!(
                std::fs::read(outside.join("f")).unwrap(),
                b"precious",
                "{way}: nothing outside removed: {outcome:?}"
            );
            assert_eq!(held(&dst.join("sub.saved/f")), b"to", "{way}: {outcome:?}");
        }
    }

    fn held(path: &Path) -> Vec<u8> {
        std::fs::read_link(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .as_os_str()
            .as_bytes()
            .to_vec()
    }

    fn failure_of(outcome: &SinkOutcome, name: &str) -> FileFailure {
        outcome
            .failures
            .iter()
            .find(|failure| failure.relative_path == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} failed: {outcome:?}"))
    }

    /// Each link made where its entry names it, holding its target's bytes —
    /// a target that leads out of the destination made as it is, its name and
    /// its target that are no text by their bytes — the directories on the
    /// way made as a file's parents are and counted; each link counted. A
    /// name taken since the comparison is that link's failure, said as a
    /// link's, and nothing is made over it. Each way a destination reaches a
    /// place.
    #[tokio::test]
    async fn each_link_is_made_holding_its_target_in_its_held_parent_and_counted() {
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let dst = base.join("dst");
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(dst.join("taken"), b"was here").unwrap();
            let sink = FsTransferSink::new(base.join("src"), dst.clone(), FsSinkConfig::default());
            let outcome = sink
                .make_links(vec![
                    a_link(b"top", b"a.txt"),
                    a_link(b"sub/deeper/l", b"../../x"),
                    a_link(b"r\xff", b"t\xfe/\x01"),
                    a_link(b"out", b"/etc/hostname"),
                    a_link(b"taken", b"other"),
                ])
                .await
                .unwrap();
            assert_eq!(held(&dst.join("top")), b"a.txt", "{way}");
            assert_eq!(held(&dst.join("sub/deeper/l")), b"../../x", "{way}");
            assert_eq!(
                held(&dst.join(OsStr::from_bytes(b"r\xff"))),
                b"t\xfe/\x01",
                "{way}"
            );
            assert_eq!(held(&dst.join("out")), b"/etc/hostname", "{way}");
            assert_eq!(sink.links_made(), 4, "{way}: {outcome:?}");
            assert_eq!(sink.directories_made(), 2, "{way}: sub and sub/deeper");
            let taken = failure_of(&outcome, "taken");
            assert_eq!(
                taken.entry_kind,
                crate::generated::ManifestEntryKind::Link,
                "{way}"
            );
            assert_eq!(taken.link_failure, crate::generated::LinkFailure::None);
            assert_eq!(std::fs::read(dst.join("taken")).unwrap(), b"was here");
            assert_eq!(outcome.files_failed_total, 1, "{way}: {outcome:?}");
            // A dry run makes none.
            let dry = FsTransferSink::new(
                base.join("src"),
                base.join("dry"),
                FsSinkConfig {
                    dry_run: true,
                    ..FsSinkConfig::default()
                },
            );
            dry.make_links(vec![a_link(b"l", b"x")]).await.unwrap();
            assert!(!base.join("dry").exists(), "{way}: a dry run makes nothing");
            assert_eq!(dry.links_made(), 0);
        }
    }

    /// TREE_FIDELITY D5, D12: the directory that is to hold a link exchanged
    /// for a link out of the destination after the link's place was resolved
    /// and before it is made (the seam slice 2's writers use): nothing is made
    /// outside, and the link fails alone. By a path looked up again, the link
    /// was made in the directory the new link leads to.
    #[tokio::test]
    async fn a_link_is_never_made_through_its_directory_exchanged_for_a_link_out() {
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let (dst, outside) = (base.join("dst"), base.join("outside"));
            std::fs::create_dir_all(dst.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let sink = FsTransferSink::new(base.join("src"), dst.clone(), FsSinkConfig::default());
            // The sink holds its parents as it makes them: the first link
            // makes `sub` known, the exchange comes before the second.
            sink.make_links(vec![a_link(b"sub/first", b"x")])
                .await
                .unwrap();
            let _exchanged =
                crate::copy::exchange_for_a_link_before_the_write_opens(&dst, "sub", &outside);
            let outcome = sink
                .make_links(vec![a_link(b"sub/second", b"y")])
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{way}: nothing made outside"
            );
            assert_eq!(outcome.files_failed_total, 1, "{way}: {outcome:?}");
            assert_eq!(
                failure_of(&outcome, "sub/second").entry_kind,
                crate::generated::ManifestEntryKind::Link
            );
            assert_eq!(sink.links_made(), 1, "{way}: the first alone");
        }
    }

    /// TREE_FIDELITY D5, D12: the directory that is to hold a link exchanged
    /// for a link out of the destination after it was HELD and before the
    /// link is made in it: the link is made in the directory held — moved
    /// aside, still the destination's — and nothing is made outside. By its
    /// path the link was made where the new link leads.
    #[tokio::test]
    async fn a_link_is_made_in_the_directory_held_whatever_takes_its_name_meanwhile() {
        for &(way, off) in crate::copy::EACH_WAY {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let _switched = crate::copy::kernel_walk_switched(&base, off);
            let (dst, outside) = (base.join("dst"), base.join("outside"));
            std::fs::create_dir_all(dst.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let (at, aside, to) = (dst.join("sub"), dst.join("sub.saved"), outside.clone());
            let hooked = dst.join("sub");
            let once = std::sync::Once::new();
            crate::copy::BEFORE_A_LINK_IS_MADE.lock().unwrap().push((
                hooked.clone(),
                Arc::new(move |_: &Path| {
                    once.call_once(|| {
                        std::fs::rename(&at, &aside).expect("move the directory aside");
                        std::os::unix::fs::symlink(&to, &at).expect("a link in its place");
                    });
                }),
            ));
            let sink = FsTransferSink::new(base.join("src"), dst.clone(), FsSinkConfig::default());
            let outcome = sink.make_links(vec![a_link(b"sub/l", b"x")]).await;
            crate::copy::BEFORE_A_LINK_IS_MADE
                .lock()
                .unwrap()
                .retain(|(under, _)| under != &hooked);
            let outcome = outcome.unwrap();
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{way}: nothing made outside: {outcome:?}"
            );
            assert_eq!(
                held(&dst.join("sub.saved/l")),
                b"x",
                "{way}: made in the directory held"
            );
        }
    }

    /// TREE_FIDELITY D5: a link whose directory is a link out of the
    /// destination is refused where its place is resolved — by the one
    /// containment chokepoint every write site uses, said as every such
    /// refusal is — and nothing is made outside.
    #[tokio::test]
    async fn a_link_beneath_a_link_out_of_the_destination_is_refused_where_it_is_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (dst, outside) = (base.join("dst"), base.join("outside"));
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dst.join("away")).unwrap();
        let sink = FsTransferSink::new(base.join("src"), dst.clone(), FsSinkConfig::default());
        let outcome = sink
            .make_links(vec![a_link(b"away/l", b"x")])
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        let refused = failure_of(&outcome, "away/l");
        assert!(
            refused
                .reason
                .contains("is a link that leads outside the destination"),
            "refused where its place is resolved: {refused:?}"
        );
        assert_eq!(sink.links_made(), 0);
    }

    /// TREE_FIDELITY D5: a destination whose filesystem makes no links — the
    /// system's `EPERM`, as FAT's — is found once a run: the first link is
    /// asked and refused; every other fails in the same kind, unasked; and a
    /// later session of the same run asks none at all.
    #[tokio::test]
    async fn a_filesystem_that_makes_no_links_is_asked_once_a_run() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let refused = crate::copy::LinkMakingRefused::new("fat-", libc::EPERM);
        let claims = Arc::new(crate::claims::DestinationClaims::new());
        let config = FsSinkConfig {
            claims: Some(Arc::clone(&claims)),
            ..FsSinkConfig::default()
        };
        let sink = FsTransferSink::new(tmp.path().join("src"), dst.clone(), config.clone());
        let outcome = sink
            .make_links(
                (0..5)
                    .map(|at| a_link(format!("fat-{at}").as_bytes(), b"x"))
                    .collect(),
            )
            .await
            .unwrap();
        assert_eq!(refused.asked(), 1, "asked once");
        assert_eq!(outcome.files_failed_total, 5, "{outcome:?}");
        for failure in &outcome.failures {
            assert_eq!(
                failure.entry_kind,
                crate::generated::ManifestEntryKind::Link
            );
            assert_eq!(
                failure.link_failure,
                crate::generated::LinkFailure::NotOnThisFilesystem,
                "{failure:?}"
            );
        }
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        assert!(claims.refuses_links(), "the run knows it");
        let again = FsTransferSink::new(tmp.path().join("src"), dst.clone(), config);
        let later = again
            .make_links(vec![a_link(b"fat-later", b"x")])
            .await
            .unwrap();
        assert_eq!(refused.asked(), 1, "a later session of the run asks none");
        assert_eq!(
            later.failures[0].link_failure,
            crate::generated::LinkFailure::NotOnThisFilesystem
        );
    }

    /// Ledger F105 (`tf-5l`): a destination that spans two filesystems, one
    /// of which makes no links (here two folders the seam puts on two
    /// devices; the system's `EPERM` for the one, as FAT's): the one is asked
    /// once a run and every later link there fails in that kind, unasked —
    /// and the other's links are all made, in this session and a later one
    /// of the same run. Known for the run as one fact, the refusal at the
    /// first folder failed every link of the second too.
    #[tokio::test]
    async fn a_filesystem_that_makes_no_links_stops_its_own_links_and_no_others() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = std::fs::canonicalize(tmp.path()).unwrap().join("dst");
        for folder in ["fat", "ext"] {
            std::fs::create_dir_all(dst.join(folder)).unwrap();
        }
        crate::copy::DEVICE_SAYS
            .lock()
            .unwrap()
            .extend([(dst.join("fat"), 1_000_001), (dst.join("ext"), 1_000_002)]);
        let refused = crate::copy::LinkMakingRefused::new("spanned-", libc::EPERM);
        let claims = Arc::new(crate::claims::DestinationClaims::new());
        let config = FsSinkConfig {
            claims: Some(Arc::clone(&claims)),
            ..FsSinkConfig::default()
        };
        let sink = FsTransferSink::new(tmp.path().join("src"), dst.clone(), config.clone());
        let outcome = sink
            .make_links(vec![
                a_link(b"fat/spanned-0", b"x"),
                a_link(b"fat/spanned-1", b"x"),
                a_link(b"ext/ok-0", b"x"),
                a_link(b"ext/ok-1", b"x"),
            ])
            .await
            .unwrap();
        let again = FsTransferSink::new(tmp.path().join("src"), dst.clone(), config);
        let later = again
            .make_links(vec![
                a_link(b"fat/spanned-later", b"x"),
                a_link(b"ext/ok-later", b"x"),
            ])
            .await
            .unwrap();
        crate::copy::DEVICE_SAYS
            .lock()
            .unwrap()
            .retain(|(under, _)| !under.starts_with(&dst));
        assert_eq!(refused.asked(), 1, "the one filesystem asked once a run");
        let failed: Vec<&str> = outcome
            .failures
            .iter()
            .chain(&later.failures)
            .map(|failure| {
                assert_eq!(
                    failure.link_failure,
                    crate::generated::LinkFailure::NotOnThisFilesystem,
                    "{failure:?}"
                );
                failure.relative_path.as_str()
            })
            .collect();
        assert_eq!(
            failed,
            ["fat/spanned-0", "fat/spanned-1", "fat/spanned-later"],
            "the links of that filesystem, and no others"
        );
        for made in ["ok-0", "ok-1", "ok-later"] {
            assert_eq!(held(&dst.join("ext").join(made)), b"x", "{made} is made");
        }
        assert_eq!(std::fs::read_dir(dst.join("fat")).unwrap().count(), 0);
    }
}
