//! ssc-6 (D-2026-09-28-1, D-2026-09-28-3): end-of-run retry passes over
//! the files that failed.
//!
//! Owner's rule: "collect all errors, then … retry at the end of the
//! transfer that will rescan and retry." After a route's main pass, if
//! it recorded per-file failures and `--retries` is non-zero, the
//! orchestrator waits `--retry-wait` seconds and runs one further
//! session limited to exactly those paths (`FileFilter.files_from`),
//! re-scanned fresh through the same machinery, pass after pass, until
//! a pass ends with no failures or `--retries` passes have run. Files
//! that land on a retry count once as transferred and leave the
//! report; files that fail again are reported once, their reason
//! marked `(retried)`. The final state is what the exit status, the
//! JSON fields and the move source-delete gate read.
//!
//! Retry passes never mirror-delete: deletions are planned by the main
//! pass from its complete source set (with the failed paths shielding
//! their destination subtrees, A19); a retry pass only transfers.
//!
//! No prompt in any mode — unattended runs must not hang — and no other
//! switch: `--retries 0` is how a caller opts out.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use std::collections::HashMap;

use blit_core::generated::{FailedPlace, TransferSummary};
use blit_core::remote::transfer::FileFailure;
use blit_core::transfer_session::local::LocalMirrorSummary;
use blit_core::transfers::remote::DelegatedPullOutcome;
use eyre::Result;

use crate::cli::TransferArgs;

/// What a pass is limited to (cr-ecm13-3): paths named by their text,
/// and — for names that are not text — by their exact bytes, `/` between
/// names. A name that is not text was asked for by the text nearest it,
/// which is another name: the file that failed was never retried, the one
/// that bears the other name was sent again, and the run ended well.
///
/// cr-r49-1: and of those, the entries the run's scan could not read
/// (`unread_text`, `unread_raw`, each within `text` or `raw`) — a
/// directory it could not list, which the pass reads again by the run's
/// own rules. Every other is the exact path that failed, and nothing below
/// it is asked for. Taken whole, a directory freed during the wait landed
/// what the run's excludes left out.
///
/// TREE_FIDELITY D7 (slice 3): and the directories' entries that failed
/// (`directory_text`, `directory_raw`, each within `text` or `raw`) — a
/// directory the destination could not make, which the pass asks for as
/// the directory it is. A list's other names carry no directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RetrySet {
    pub text: HashSet<PathBuf>,
    pub raw: HashSet<Vec<u8>>,
    pub unread_text: HashSet<PathBuf>,
    pub unread_raw: HashSet<Vec<u8>>,
    pub directory_text: HashSet<PathBuf>,
    pub directory_raw: HashSet<Vec<u8>>,
}

impl RetrySet {
    fn len(&self) -> usize {
        self.text.len() + self.raw.len()
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.raw.is_empty()
    }

    /// The entries the run's scan could not read, and (TREE_FIDELITY D7)
    /// the directories' entries, kept to those this set holds.
    fn keeping_marks(mut self, from: &RetrySet) -> RetrySet {
        self.unread_text = from.unread_text.intersection(&self.text).cloned().collect();
        self.unread_raw = from.unread_raw.intersection(&self.raw).cloned().collect();
        self.directory_text = from
            .directory_text
            .intersection(&self.text)
            .cloned()
            .collect();
        self.directory_raw = from
            .directory_raw
            .intersection(&self.raw)
            .cloned()
            .collect();
        self
    }

    fn intersection(&self, other: &RetrySet) -> RetrySet {
        RetrySet {
            text: self.text.intersection(&other.text).cloned().collect(),
            raw: self.raw.intersection(&other.raw).cloned().collect(),
            ..RetrySet::default()
        }
        .keeping_marks(self)
    }

    fn difference(&self, other: &RetrySet) -> RetrySet {
        RetrySet {
            text: self.text.difference(&other.text).cloned().collect(),
            raw: self.raw.difference(&other.raw).cloned().collect(),
            ..RetrySet::default()
        }
        .keeping_marks(self)
    }

    /// Limit a pass to this set.
    fn limit(self, args: &mut TransferArgs) {
        args.retry_only = Some(self.text);
        args.retry_only_raw = (!self.raw.is_empty()).then_some(self.raw);
        args.retry_unread = (!self.unread_text.is_empty()).then_some(self.unread_text);
        args.retry_unread_raw = (!self.unread_raw.is_empty()).then_some(self.unread_raw);
        args.retry_directories = (!self.directory_text.is_empty()).then_some(self.directory_text);
        args.retry_directories_raw = (!self.directory_raw.is_empty()).then_some(self.directory_raw);
    }

    /// Name `path` (its `raw` bytes where it has them) in this set, as an
    /// entry the run's scan could not read when `unread` says so, and
    /// (TREE_FIDELITY D7) as a directory's entry when `directory` does.
    fn insert(&mut self, path: &str, raw: Option<&[u8]>, unread: bool, directory: bool) {
        match raw {
            Some(raw) if !raw.is_empty() => {
                self.raw.insert(raw.to_vec());
                if unread {
                    self.unread_raw.insert(raw.to_vec());
                }
                if directory {
                    self.directory_raw.insert(raw.to_vec());
                }
            }
            _ => {
                self.text.insert(PathBuf::from(path));
                if unread {
                    self.unread_text.insert(PathBuf::from(path));
                }
                if directory {
                    self.directory_text.insert(PathBuf::from(path));
                }
            }
        }
    }
}

/// `raw` at the places of `paths`: itself when it has one entry for every
/// path, and nothing at every place otherwise.
fn at_their_places(paths: &[String], raw: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if raw.len() == paths.len() {
        raw.to_vec()
    } else {
        vec![Vec::new(); paths.len()]
    }
}

/// The list as it goes back into a summary: none when no path has bytes.
fn where_any(raw: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if raw.iter().all(Vec::is_empty) {
        Vec::new()
    } else {
        raw.to_vec()
    }
}

/// cr-r49-1: `marks` (whether each is unread, or — TREE_FIDELITY D7 — what
/// each is the entry of) at the places of `paths`: itself when it has one
/// entry for every path, and the default — not unread, a file's — at every
/// place otherwise.
fn marks_at_their_places<T: Clone + Default>(paths: &[String], marks: &[T]) -> Vec<T> {
    if marks.len() == paths.len() {
        marks.to_vec()
    } else {
        vec![T::default(); paths.len()]
    }
}

/// The marks as they go back into a summary: none when every path's is the
/// default.
fn marks_where_any<T: Clone + Default + PartialEq>(marks: &[T]) -> Vec<T> {
    if marks.iter().any(|mark| *mark != T::default()) {
        marks.to_vec()
    } else {
        Vec::new()
    }
}

/// A file's entry, as `failed_paths_kind` marks one (TREE_FIDELITY D7).
const A_FILES: i32 = blit_core::generated::ManifestEntryKind::File as i32;

/// [`PassFailures::reported`]'s report.
type Reported = (
    Vec<FileFailure>,
    Vec<String>,
    Vec<Vec<u8>>,
    Vec<bool>,
    Vec<i32>,
);

/// The failure report of one pass, in the one shape every route
/// produces: the exact count, the named (capped) report, and the exact
/// path set the next pass retries.
#[derive(Clone, Debug, Default)]
pub(crate) struct PassFailures {
    pub files_failed: u64,
    pub failures: Vec<FileFailure>,
    pub failed_paths: Vec<String>,
    pub failed_paths_truncated: bool,
    /// cr-ecm13-3: the exact bytes of each of `failed_paths` whose name is
    /// not text, at its place, and nothing at the place of one that is.
    /// Always one entry for every path.
    pub failed_paths_raw: Vec<Vec<u8>>,
    /// cr-r49-1: whether each of `failed_paths` is an entry the source's
    /// scan could not read, at its place. Always one entry for every path.
    pub failed_paths_unread: Vec<bool>,
    /// TREE_FIDELITY D7 (slice 3): what each of `failed_paths` is the entry
    /// of — slice 5: a file's, a directory's or a link's
    /// (`ManifestEntryKind` values) — at its place. Always one entry for every
    /// path.
    pub failed_paths_kind: Vec<i32>,
    /// The same for `left_in_place`: the names that are not text among
    /// those, by their bytes (a list of its own, as the wire has it).
    pub left_in_place_raw: Vec<Vec<u8>>,
    /// cr-rework-1: the exact subset of `failed_paths` whose failure left
    /// this run's own incomplete copy at the destination, and whether the
    /// sender could carry all of it.
    pub left_in_place: Vec<String>,
    pub left_in_place_truncated: bool,
    /// cr-rework-3: the failed paths whose incomplete copy the pass that
    /// produced this report positively removed, and whether all fit.
    pub removed_incomplete: Vec<String>,
    pub removed_incomplete_truncated: bool,
    /// manifest-key-display-text: the same for the names that are not text,
    /// by their bytes (a list of its own, as the wire has it).
    pub removed_incomplete_raw: Vec<Vec<u8>>,
    /// cr-ssc6-1: failures no retry pass was ever given — the unnamed
    /// remainder of a truncated retry set. They stay failed (they were
    /// never observed to converge), are counted in `files_failed`, and
    /// are reported once as a synthesized entry.
    pub unretried: u64,
    /// D-2026-11-24-1: the report's failures were marked as ones that
    /// survived a retry — said here, never read back from their reasons,
    /// whose words may be anything, a file's name among them.
    pub retried: bool,
    /// cr-ecm38-5: the named failures no pass was given — withheld, such as
    /// a leftover not known under --ignore-existing — kept by name with
    /// their reasons (`withheld`) and identities (`withheld_paths`, text and
    /// bytes, empty for a text name), outside what the next pass is given.
    /// Counted in `unretried` with the anonymous remainder; the summary names
    /// them beside the pass's own failures. Counted alone, they lost their
    /// names and reasons.
    pub withheld: Vec<FileFailure>,
    pub withheld_paths: Vec<(String, Vec<u8>)>,
    /// TRANSFER_RULINGS T2: the names not copied because their destination
    /// file is one the run vouched for under another name — never given to
    /// a retry pass (sent again, the name would be written over the file
    /// that won), carried to the end with their failures, both names exact.
    pub clashes: Vec<blit_core::claims::SameFile>,
    pub clashes_truncated: bool,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at each failed
    /// entry's place at the destination as the pass that last tried it
    /// ended, by its identity (text, and bytes — empty for a text name); an
    /// entry not here is not known. Carried to the end with its failure, for
    /// the run's record and a later retry.
    pub places: HashMap<(String, Vec<u8>), FailedPlace>,
}

/// TRANSFER_RULINGS T2 (a later retry): `place` at the places of `paths`
/// (with `raw` at theirs), by identity.
fn places_by_identity(
    paths: &[String],
    raw: &[Vec<u8>],
    place: &[FailedPlace],
) -> HashMap<(String, Vec<u8>), FailedPlace> {
    paths
        .iter()
        .enumerate()
        .filter_map(|(at, path)| {
            let place = place.get(at)?;
            let bytes = raw.get(at).cloned().unwrap_or_default();
            Some(((path.clone(), bytes), place.clone()))
        })
        .collect()
}

/// The places as a summary carries them, at the places of `paths` (with
/// `raw` at theirs): none at all when none is known.
fn places_at(
    places: &HashMap<(String, Vec<u8>), FailedPlace>,
    paths: &[String],
    raw: &[Vec<u8>],
) -> Vec<FailedPlace> {
    let listed: Vec<FailedPlace> = paths
        .iter()
        .enumerate()
        .map(|(at, path)| {
            let bytes = raw.get(at).cloned().unwrap_or_default();
            places
                .get(&(path.clone(), bytes))
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    if listed.iter().all(|place| *place == FailedPlace::default()) {
        Vec::new()
    } else {
        listed
    }
}

impl PassFailures {
    pub(crate) fn from_summary(summary: &TransferSummary) -> Self {
        Self {
            files_failed: summary.files_failed,
            failures: super::failures::failures_of(summary),
            failed_paths: summary.failed_paths.clone(),
            failed_paths_truncated: summary.failed_paths_truncated,
            failed_paths_raw: at_their_places(&summary.failed_paths, &summary.failed_paths_raw),
            failed_paths_unread: marks_at_their_places(
                &summary.failed_paths,
                &summary.failed_paths_unread,
            ),
            failed_paths_kind: marks_at_their_places(
                &summary.failed_paths,
                &summary.failed_paths_kind,
            ),
            left_in_place_raw: summary.left_in_place_raw.clone(),
            left_in_place: summary.left_in_place.clone(),
            left_in_place_truncated: summary.left_in_place_truncated,
            removed_incomplete: summary.removed_incomplete.clone(),
            removed_incomplete_truncated: summary.removed_incomplete_truncated,
            removed_incomplete_raw: summary.removed_incomplete_raw.clone(),
            unretried: 0,
            retried: false,
            withheld: Vec::new(),
            withheld_paths: Vec::new(),
            clashes: blit_core::remote::transfer::sink::clashes_from_wire(&summary.clashes),
            clashes_truncated: summary.clashes_truncated,
            places: places_by_identity(
                &summary.failed_paths,
                &at_their_places(&summary.failed_paths, &summary.failed_paths_raw),
                &summary.failed_paths_place,
            ),
        }
    }

    pub(crate) fn from_local(summary: &LocalMirrorSummary) -> Self {
        Self {
            files_failed: summary.files_failed,
            failures: summary.failures.clone(),
            failed_paths: summary.failed_paths.clone(),
            failed_paths_truncated: summary.failed_paths_truncated,
            failed_paths_raw: at_their_places(&summary.failed_paths, &summary.failed_paths_raw),
            failed_paths_unread: marks_at_their_places(
                &summary.failed_paths,
                &summary.failed_paths_unread,
            ),
            failed_paths_kind: marks_at_their_places(
                &summary.failed_paths,
                &summary.failed_paths_kind,
            ),
            left_in_place_raw: summary.left_in_place_raw.clone(),
            left_in_place: summary.left_in_place.clone(),
            left_in_place_truncated: summary.left_in_place_truncated,
            removed_incomplete: summary.removed_incomplete.clone(),
            removed_incomplete_truncated: summary.removed_incomplete_truncated,
            removed_incomplete_raw: summary.removed_incomplete_raw.clone(),
            unretried: 0,
            retried: false,
            withheld: Vec::new(),
            withheld_paths: Vec::new(),
            clashes: summary.clashes.clone(),
            clashes_truncated: summary.clashes_truncated,
            places: places_by_identity(
                &summary.failed_paths,
                &at_their_places(&summary.failed_paths, &summary.failed_paths_raw),
                &summary.failed_paths_place,
            ),
        }
    }

    pub(crate) fn from_delegated(outcome: &DelegatedPullOutcome) -> Self {
        let (paths, truncated) = outcome.failed_paths();
        let (left, left_truncated) = outcome.left_in_place();
        let (removed, removed_truncated) = outcome.removed_incomplete();
        Self {
            files_failed: outcome.files_failed(),
            failures: outcome.contained_failures(),
            failed_paths: paths.to_vec(),
            failed_paths_truncated: truncated,
            failed_paths_raw: at_their_places(paths, outcome.failed_paths_raw()),
            failed_paths_unread: marks_at_their_places(paths, outcome.failed_paths_unread()),
            failed_paths_kind: marks_at_their_places(paths, outcome.failed_paths_kind()),
            left_in_place_raw: outcome.left_in_place_raw().to_vec(),
            left_in_place: left.to_vec(),
            left_in_place_truncated: left_truncated,
            removed_incomplete: removed.to_vec(),
            removed_incomplete_truncated: removed_truncated,
            removed_incomplete_raw: outcome.removed_incomplete_raw().to_vec(),
            unretried: 0,
            retried: false,
            withheld: Vec::new(),
            withheld_paths: Vec::new(),
            clashes: blit_core::remote::transfer::sink::clashes_from_wire(&outcome.summary.clashes),
            clashes_truncated: outcome.summary.clashes_truncated,
            places: places_by_identity(
                paths,
                &at_their_places(paths, outcome.failed_paths_raw()),
                &outcome.summary.failed_paths_place,
            ),
        }
    }

    /// TRANSFER_RULINGS T2 (a later retry): the clashes the run this one
    /// retries recorded — names a retry does not send, for sent again each
    /// would be written over the file that won — carried as this run's
    /// failures from its start, both names exact, the place each holds
    /// another name's file.
    fn carry_clashes(&mut self, clashes: &[blit_core::claims::SameFile]) {
        for clash in clashes {
            let raw = clash.name.raw.clone().unwrap_or_default();
            self.failures.push(FileFailure {
                relative_path: clash.name.text.clone(),
                reason: clash.to_string(),
                raw_relative_path: clash.name.raw.clone(),
                same_file_as: Some(clash.other.clone()),
                ..FileFailure::default()
            });
            self.failed_paths_raw
                .resize(self.failed_paths.len(), Vec::new());
            self.failed_paths_unread
                .resize(self.failed_paths.len(), false);
            self.failed_paths_kind
                .resize(self.failed_paths.len(), A_FILES);
            self.failed_paths.push(clash.name.text.clone());
            self.failed_paths_raw.push(raw.clone());
            self.failed_paths_unread.push(false);
            self.failed_paths_kind.push(A_FILES);
            self.places.insert(
                (clash.name.text.clone(), raw),
                blit_core::claims::place_to_wire(Some(&blit_core::claims::Place::OtherName(
                    clash.other.clone(),
                ))),
            );
            self.files_failed = self.files_failed.saturating_add(1);
            self.clashes.push(clash.clone());
        }
    }

    /// TRANSFER_RULINGS T2: the clashes' names — and, where the list was cut,
    /// those the report names as clashes — which no pass is given.
    fn clash_set(&self) -> RetrySet {
        let mut set = RetrySet::default();
        let mut add = |text: &str, raw: Option<&Vec<u8>>| match raw {
            Some(raw) => {
                set.raw.insert(raw.clone());
            }
            None => {
                set.text.insert(PathBuf::from(text));
            }
        };
        for clash in &self.clashes {
            add(&clash.name.text, clash.name.raw.as_ref());
        }
        for failure in self
            .failures
            .iter()
            .filter(|failure| failure.same_file_as.is_some() && !failure.path_shortened)
        {
            add(&failure.relative_path, failure.raw_relative_path.as_ref());
        }
        set
    }

    /// Whether the failure of `text` (bytes `raw`, empty for a text name) is
    /// one of the clashes.
    fn is_clash(clashes: &RetrySet, text: &str, raw: &[u8]) -> bool {
        if raw.is_empty() {
            clashes.text.contains(std::path::Path::new(text))
        } else {
            clashes.raw.contains(raw)
        }
    }

    /// The set the next pass is limited to. The exact set when the
    /// sender could carry it; otherwise the named report's paths, with
    /// `truncated` telling the caller to say so.
    fn retry_set(&self) -> (RetrySet, bool) {
        let (set, truncated) = self.retry_set_with_clashes();
        // TRANSFER_RULINGS T2: a clash is not sent again.
        (set.difference(&self.clash_set()), truncated)
    }

    fn retry_set_with_clashes(&self) -> (RetrySet, bool) {
        // cr-ecm13-3: each path by its text, or — where its name is not
        // text — by its bytes and by nothing else.
        // cr-r49-1: and as an entry the scan could not read where the
        // destination said so; TREE_FIDELITY D7: and as a directory's entry.
        let exact = || {
            let mut set = RetrySet::default();
            for (at, path) in self.failed_paths.iter().enumerate() {
                let unread = self.failed_paths_unread.get(at).copied().unwrap_or(false);
                let directory = self.failed_paths_kind.get(at).copied()
                    == Some(blit_core::generated::ManifestEntryKind::Directory as i32);
                set.insert(
                    path,
                    self.failed_paths_raw.get(at).map(Vec::as_slice),
                    unread,
                    directory,
                );
            }
            set
        };
        // cr-fix2-2: the exact set is exact only when every counted
        // failure has a path in it (the unretried remainder is carried
        // separately). A peer that counted failures it could not name
        // (`scan_failures_dropped`) may still send `truncated = false`
        // when its named paths fit; the count exposes the gap, and the
        // set is then inexact — the difference must survive as unretried,
        // never be cleared by a later clean pass.
        let represented = (self.failed_paths.len() as u64).saturating_add(self.unretried);
        let all_represented = self.files_failed <= represented;
        if !self.failed_paths_truncated && !self.failed_paths.is_empty() && all_represented {
            return (exact(), false);
        }
        if !self.failed_paths_truncated && !self.failed_paths.is_empty() {
            return (exact(), true);
        }
        let truncated =
            self.failed_paths_truncated || (self.files_failed as usize) > self.failures.len();
        // cr-ecm37-5: a list cut for size still names exactly every file it
        // carries — with the report's names, that is what the pass is given.
        // Given the report's alone, 260 long names, each report entry's path
        // shortened, retried none of the 225 the list carried.
        let mut named = exact();
        // cr-ecm36-3: a path the report shortened names no file to retry.
        // cr-r49-1: each by the report's own mark of what it is.
        for failure in self
            .failures
            .iter()
            .filter(|failure| !failure.path_shortened)
        {
            named.insert(
                &failure.relative_path,
                failure.raw_relative_path.as_deref(),
                failure.unread,
                failure.entry_kind == blit_core::generated::ManifestEntryKind::Directory,
            );
        }
        (named, truncated)
    }

    /// cr-win-1 / cr-rework-1: the failed paths whose failure left this
    /// run's own incomplete copy at the destination — the exact set the
    /// destination sends beside `failed_paths`, never the capped report.
    fn left_in_place(&self) -> RetrySet {
        RetrySet {
            text: self.left_in_place.iter().map(PathBuf::from).collect(),
            raw: self.left_in_place_raw.iter().cloned().collect(),
            ..RetrySet::default()
        }
    }

    /// cr-ecm37-3: the failed files whose failure may or may not have left
    /// this run's copy — the destination could not be looked at — by the
    /// report's flag. One whose path the report shortened names no file;
    /// the destination marks the account inexact for it.
    fn left_unknown(&self) -> RetrySet {
        let mut set = RetrySet::default();
        for failure in self
            .failures
            .iter()
            .filter(|failure| failure.left_unknown && !failure.path_shortened)
        {
            match &failure.raw_relative_path {
                Some(raw) => {
                    set.raw.insert(raw.clone());
                }
                None => {
                    set.text.insert(PathBuf::from(&failure.relative_path));
                }
            }
        }
        set
    }

    /// The set the next pass is given, the leftovers among it, and whether
    /// it is short of the failures (see the retry loop). Under
    /// `--ignore-existing`, a failure whose leftover cannot be classified is
    /// not given: every one past a cut leftover list, and (cr-ecm37-3) each
    /// one the destination could not tell — retried with the flag its
    /// partial would be kept as a file the user put there, retried as a
    /// leftover a file put there since would be overwritten. They stay
    /// reported as not retried.
    fn pass_set(&self, ignore_existing: bool) -> (RetrySet, RetrySet, bool) {
        let (set, truncated) = self.retry_set();
        if !ignore_existing {
            return (set, RetrySet::default(), truncated);
        }
        let left = self.left_in_place().intersection(&set);
        if self.left_in_place_truncated {
            return (left.clone(), left, true);
        }
        let unknown = self.left_unknown().intersection(&set);
        if unknown.is_empty() {
            (set, left, truncated)
        } else {
            (set.difference(&unknown), left, true)
        }
    }

    /// cr-ecm38-5: the report as a summary carries it — the pass's own
    /// failures and the withheld ones, each with its identity in the list:
    /// `(failures, paths, raw at their places, unread at their places,
    /// directory at their places)`. cr-r49-1: a withheld failure is a
    /// write's, never an entry the scan could not read — nor (TREE_FIDELITY
    /// D7) a directory's, which leaves no copy to withhold for.
    fn reported(&self) -> Reported {
        let mut failures = self.failures.clone();
        failures.extend(self.withheld.iter().cloned());
        let mut paths = self.failed_paths.clone();
        let mut raw = at_their_places(&self.failed_paths, &self.failed_paths_raw);
        let mut unread = marks_at_their_places(&self.failed_paths, &self.failed_paths_unread);
        let mut directory = marks_at_their_places(&self.failed_paths, &self.failed_paths_kind);
        for (path, bytes) in &self.withheld_paths {
            paths.push(path.clone());
            raw.push(bytes.clone());
            unread.push(false);
            directory.push(A_FILES);
        }
        (failures, paths, raw, unread, directory)
    }

    /// Fold a second session of the same pass into this report.
    fn merge(&mut self, other: PassFailures) {
        self.files_failed = self.files_failed.saturating_add(other.files_failed);
        self.failures.extend(other.failures);
        self.failed_paths.extend(other.failed_paths);
        self.failed_paths_raw.extend(other.failed_paths_raw);
        self.failed_paths_unread.extend(other.failed_paths_unread);
        self.failed_paths_kind.extend(other.failed_paths_kind);
        self.left_in_place_raw.extend(other.left_in_place_raw);
        self.failed_paths_truncated |= other.failed_paths_truncated;
        self.left_in_place.extend(other.left_in_place);
        self.left_in_place_truncated |= other.left_in_place_truncated;
        self.removed_incomplete.extend(other.removed_incomplete);
        self.removed_incomplete_truncated |= other.removed_incomplete_truncated;
        self.removed_incomplete_raw
            .extend(other.removed_incomplete_raw);
        self.unretried = self.unretried.saturating_add(other.unretried);
        self.withheld.extend(other.withheld);
        self.withheld_paths.extend(other.withheld_paths);
        self.clashes.extend(other.clashes);
        self.clashes_truncated |= other.clashes_truncated;
        self.places.extend(other.places);
    }

    /// Mark every remaining failure as one that survived a retry — once:
    /// the report says whether it was marked (D-2026-11-24-1), not its
    /// reasons' words. The ones no pass could reach stay a count,
    /// `unretried`, which the report renders as its own line: never a
    /// failure of a made-up name, which a real file can have (cr-ecm34-7).
    fn mark_retried(&mut self) {
        if std::mem::replace(&mut self.retried, true) {
            return;
        }
        // TRANSFER_RULINGS T2: a clash was not retried, and is not said to be.
        for failure in self
            .failures
            .iter_mut()
            .filter(|failure| failure.same_file_as.is_none())
        {
            failure.reason.push_str(RETRIED_SUFFIX);
        }
    }

    /// cr-ssc6-1: fold one pass's result over the set it was given. A
    /// pass positively accounts for every path it was asked to retry — a
    /// scoped scan reports what it could not enumerate as that file's
    /// failure (`ManifestComplete.scan_failures`), and the diff/sink
    /// report the rest — so its failure report IS the pending set of the
    /// paths it retried. What the pass was never given (the unnamed
    /// remainder of a truncated set) is carried forward unchanged.
    fn after_pass(
        &self,
        given: &RetrySet,
        truncated: bool,
        mut next: PassFailures,
    ) -> PassFailures {
        let retried = given.len();
        // TRANSFER_RULINGS T2: the clashes are carried, not retried — nor
        // counted among the failures no pass was given.
        let clashes = self.clash_set();
        let carried_failures: Vec<FileFailure> = self
            .failures
            .iter()
            .filter(|failure| {
                !failure.path_shortened
                    && Self::is_clash(
                        &clashes,
                        &failure.relative_path,
                        failure.raw_relative_path.as_deref().unwrap_or_default(),
                    )
            })
            .cloned()
            .collect();
        // cr-r49-1: each with its own marks, at its place.
        let carried_paths: Vec<(String, Vec<u8>, bool, i32)> = self
            .failed_paths
            .iter()
            .enumerate()
            .map(|(at, path)| {
                (
                    path.clone(),
                    self.failed_paths_raw.get(at).cloned().unwrap_or_default(),
                    self.failed_paths_unread.get(at).copied().unwrap_or(false),
                    self.failed_paths_kind.get(at).copied().unwrap_or(A_FILES),
                )
            })
            .filter(|(path, raw, _, _)| Self::is_clash(&clashes, path, raw))
            .collect();
        let carried_count = carried_paths.len() as u64;
        let previously_named = self
            .files_failed
            .saturating_sub(self.unretried)
            .saturating_sub(carried_count);
        let not_given = if truncated {
            previously_named.saturating_sub(retried as u64)
        } else {
            0
        };
        next.unretried = self.unretried.saturating_add(not_given);
        next.files_failed = next
            .files_failed
            .saturating_add(next.unretried)
            .saturating_add(carried_count);
        let mut carried_clashes = self.clashes.clone();
        carried_clashes.append(&mut next.clashes);
        next.clashes = carried_clashes;
        next.clashes_truncated |= self.clashes_truncated;
        let mut failures = carried_failures;
        failures.append(&mut next.failures);
        next.failures = failures;
        let at_places = at_their_places(&next.failed_paths, &next.failed_paths_raw);
        // cr-r49-1: the marks stay one for every path, at its place.
        let unread_at_places = marks_at_their_places(&next.failed_paths, &next.failed_paths_unread);
        let directory_at_places =
            marks_at_their_places(&next.failed_paths, &next.failed_paths_kind);
        let mut paths = Vec::with_capacity(carried_paths.len() + next.failed_paths.len());
        let mut raw = Vec::with_capacity(paths.capacity());
        let mut unread = Vec::with_capacity(paths.capacity());
        let mut directory = Vec::with_capacity(paths.capacity());
        for (path, bytes, mark, directory_mark) in carried_paths {
            paths.push(path);
            raw.push(bytes);
            unread.push(mark);
            directory.push(directory_mark);
        }
        paths.append(&mut next.failed_paths);
        raw.extend(at_places);
        unread.extend(unread_at_places);
        directory.extend(directory_at_places);
        next.failed_paths = paths;
        next.failed_paths_raw = raw;
        next.failed_paths_unread = unread;
        next.failed_paths_kind = directory;
        // cr-ecm38-5: those of them this report names go on by name, with
        // their reasons, beside the anonymous remainder.
        next.withheld = self.withheld.clone();
        next.withheld_paths = self.withheld_paths.clone();
        // TRANSFER_RULINGS T2 (a later retry): each entry's place as the pass
        // that last tried it found it — a carried clash's and a withheld
        // entry's from before, a retried one's from this pass.
        let mut places = self.places.clone();
        places.extend(std::mem::take(&mut next.places));
        next.places = places;
        if truncated {
            let was_given = |path: &str, bytes: &[u8]| {
                if bytes.is_empty() {
                    given.text.contains(std::path::Path::new(path))
                } else {
                    given.raw.contains(bytes)
                }
            };
            for (at, path) in self.failed_paths.iter().enumerate() {
                let bytes = self.failed_paths_raw.get(at).cloned().unwrap_or_default();
                if !was_given(path, &bytes) && !Self::is_clash(&clashes, path, &bytes) {
                    next.withheld_paths.push((path.clone(), bytes));
                }
            }
            for failure in &self.failures {
                let bytes = failure.raw_relative_path.clone().unwrap_or_default();
                if !failure.path_shortened
                    && !was_given(&failure.relative_path, &bytes)
                    && !Self::is_clash(&clashes, &failure.relative_path, &bytes)
                {
                    next.withheld.push(failure.clone());
                }
            }
        }
        // cr-rework-2: a leftover stays this run's own copy for as long as
        // its path keeps failing. A pass that failed it on the source side
        // never touched the copy, so its report — which names no leftover
        // for the path — cannot un-classify it; only a path that succeeded
        // leaves the set. cr-rework-3: nor does one whose copy the pass
        // positively removed — it is an ordinary failure from then on, and
        // a file that appears at the path later is protected by
        // --ignore-existing like any other. If the removed set did not
        // fit, a prior leftover it does not name may or may not still be
        // there: it is carried as neither, and classification is marked
        // incomplete, so the next pass retries only the leftovers it can
        // name and leaves the rest reported as not retried.
        // manifest-key-display-text: each list by the exact name — a name
        // that is text by its text, one that is not by its bytes. (By the
        // text alone, a twin still failing kept a text name's leftover, and
        // one removed struck its twin's.)
        let still_failing: HashSet<&str> = next
            .failed_paths
            .iter()
            .enumerate()
            .filter(|(at, _)| next.failed_paths_raw.get(*at).is_none_or(Vec::is_empty))
            .map(|(_, path)| path.as_str())
            .collect();
        let removed: HashSet<&str> = next.removed_incomplete.iter().map(String::as_str).collect();
        let removed_raw: HashSet<&[u8]> = next
            .removed_incomplete_raw
            .iter()
            .map(Vec::as_slice)
            .collect();
        let mut left: HashSet<String> = std::mem::take(&mut next.left_in_place)
            .into_iter()
            .collect();
        let carried: Vec<&String> = self
            .left_in_place
            .iter()
            .filter(|path| still_failing.contains(path.as_str()))
            .filter(|path| !removed.contains(path.as_str()))
            .filter(|path| !left.contains(*path))
            .collect();
        // cr-ecm13-3: the same for the names that are not text, each by
        // its bytes.
        let still_failing_raw: HashSet<&[u8]> = next
            .failed_paths_raw
            .iter()
            .filter(|raw| !raw.is_empty())
            .map(Vec::as_slice)
            .collect();
        let mut left_raw: HashSet<Vec<u8>> = std::mem::take(&mut next.left_in_place_raw)
            .into_iter()
            .collect();
        let carried_raw: Vec<&Vec<u8>> = self
            .left_in_place_raw
            .iter()
            .filter(|raw| still_failing_raw.contains(raw.as_slice()))
            .filter(|raw| !removed_raw.contains(raw.as_slice()))
            .filter(|raw| !left_raw.contains(*raw))
            .collect();
        let ambiguous =
            next.removed_incomplete_truncated && (!carried.is_empty() || !carried_raw.is_empty());
        if !ambiguous {
            left.extend(carried.into_iter().cloned());
            left_raw.extend(carried_raw.into_iter().cloned());
        }
        let mut left_raw: Vec<Vec<u8>> = left_raw.into_iter().collect();
        left_raw.sort();
        next.left_in_place_raw = left_raw;
        let mut left: Vec<String> = left.into_iter().collect();
        left.sort();
        next.left_in_place = left;
        next.left_in_place_truncated |= self.left_in_place_truncated || ambiguous;
        next
    }

    /// Write the final state back onto a wire-shaped summary.
    pub(crate) fn apply_to_summary(&self, summary: &mut TransferSummary) {
        summary.files_failed = self.files_failed;
        // cr-ecm37-5: each entry linked to its exact name in the list; and
        // cr-ecm38-5: the withheld named beside the pass's own.
        let (failures, paths, raw, unread, directory) = self.reported();
        summary.failures = blit_core::remote::transfer::sink::failures_to_report(
            &failures,
            &paths,
            &where_any(&raw),
        );
        summary.failed_paths = paths;
        summary.failed_paths_truncated = self.failed_paths_truncated;
        summary.failed_paths_raw = where_any(&raw);
        summary.failed_paths_unread = marks_where_any(&unread);
        summary.failed_paths_kind = marks_where_any(&directory);
        summary.left_in_place_raw = self.left_in_place_raw.clone();
        summary.left_in_place = self.left_in_place.clone();
        summary.left_in_place_truncated = self.left_in_place_truncated;
        summary.removed_incomplete = self.removed_incomplete.clone();
        summary.removed_incomplete_truncated = self.removed_incomplete_truncated;
        summary.removed_incomplete_raw = self.removed_incomplete_raw.clone();
        let (clashes, cut) = blit_core::remote::transfer::sink::clashes_to_wire(&self.clashes);
        summary.clashes = clashes;
        summary.clashes_truncated = self.clashes_truncated || cut;
        summary.failed_paths_place = places_at(&self.places, &summary.failed_paths, &raw);
    }

    /// Write the final state back onto a local summary.
    pub(crate) fn apply_to_local(&self, summary: &mut LocalMirrorSummary) {
        summary.files_failed = self.files_failed;
        // cr-ecm38-5: the withheld named beside the pass's own.
        let (failures, paths, raw, unread, directory) = self.reported();
        summary.failures = failures;
        summary.failed_paths = paths;
        summary.failed_paths_truncated = self.failed_paths_truncated;
        summary.failed_paths_raw = where_any(&raw);
        summary.failed_paths_unread = marks_where_any(&unread);
        summary.failed_paths_kind = marks_where_any(&directory);
        summary.left_in_place_raw = self.left_in_place_raw.clone();
        summary.left_in_place = self.left_in_place.clone();
        summary.left_in_place_truncated = self.left_in_place_truncated;
        summary.removed_incomplete = self.removed_incomplete.clone();
        summary.removed_incomplete_truncated = self.removed_incomplete_truncated;
        summary.removed_incomplete_raw = self.removed_incomplete_raw.clone();
        summary.clashes = self.clashes.clone();
        summary.clashes_truncated = self.clashes_truncated;
        summary.failed_paths_place = places_at(&self.places, &summary.failed_paths, &raw);
    }
}

/// TRANSFER_RULINGS T2 (a later retry): a retry left nothing to send — every
/// file its run failed is a name that run recorded as the same file at the
/// destination as another source name, which a retry does not send
/// (`TransferArgs::retry_clashes`, carried as its failures). How many such
/// names, by those facts; `None` for any other run.
pub(crate) fn nothing_left_to_send(args: &TransferArgs) -> Option<usize> {
    let clashes = args
        .retry_clashes
        .as_ref()
        .filter(|clashes| !clashes.is_empty())?;
    let none_sent = args.retry_only.as_ref().is_some_and(HashSet::is_empty)
        && args.retry_only_raw.as_ref().is_none_or(HashSet::is_empty);
    none_sent.then_some(clashes.len())
}

/// What such a retry says in place of a summary of what it sent.
pub(crate) fn nothing_left_line(clashes: usize) -> String {
    format!(
        "Nothing sent: every file left to retry ({clashes}) is the same file at the destination \
         as another source name, and a retry does not send it."
    )
}

/// Appended to the reason of a file that failed again on a retry pass.
pub(crate) const RETRIED_SUFFIX: &str = " (retried)";

/// cr-ssc6-3: `--detach` hands the transfer to the destination daemon
/// and exits before any summary exists, so no retry pass can run on this
/// side; a daemon-owned retry would need the pass loop and its switches
/// on the wire (recorded as a known gap). Rather than accept `--retries`
/// silently, a detached run says so once — unless the caller already
/// opted out with `--retries 0`. Returned as text so the notice is
/// testable; the caller prints it to stderr.
pub(crate) fn detach_retry_notice(args: &TransferArgs) -> Option<String> {
    if !args.detach || args.retries == 0 {
        return None;
    }
    Some(format!(
        "retry passes are not applied to detached jobs (--retries {} ignored); \
         pass --retries 0 to silence this notice",
        args.retries
    ))
}

/// What one retry pass returns to the loop.
pub(crate) struct PassResult {
    pub files_transferred: u64,
    pub bytes_transferred: u64,
    /// TREE_FIDELITY D9 (slice 3): the directories the pass made — one
    /// whose entry failed on an earlier pass among them.
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the pass made — one whose
    /// entry failed on an earlier pass among them.
    pub links_made: u64,
    pub failures: PassFailures,
    /// TREE_FIDELITY D9 (slice 4, mend 1): what the pass's walk met at a
    /// name it was given and did not carry (a file that failed, become a
    /// FIFO since) — no failure of the pass, and the run's.
    pub not_carried: blit_core::not_carried::NotCarriedCounts,
    /// cr-ssc6-4: carrier and resume facts of the pass, folded into the
    /// final summary (OR / sum) so a retry that fell back to the
    /// in-stream carrier or resumed block-wise is reported as such.
    pub in_stream_carrier_used: bool,
    pub files_resumed: u64,
}

impl PassResult {
    /// Fold a second session of the same pass into this result.
    fn merge(&mut self, other: PassResult) {
        self.files_transferred = self
            .files_transferred
            .saturating_add(other.files_transferred);
        self.bytes_transferred = self
            .bytes_transferred
            .saturating_add(other.bytes_transferred);
        self.directories_made = self.directories_made.saturating_add(other.directories_made);
        self.links_made = self.links_made.saturating_add(other.links_made);
        self.failures.merge(other.failures);
        self.not_carried.add_all(&other.not_carried);
        self.in_stream_carrier_used |= other.in_stream_carrier_used;
        self.files_resumed = self.files_resumed.saturating_add(other.files_resumed);
    }
}

/// What the loop hands back for the route to fold into its final
/// summary: the files and bytes the retries added, the final failure
/// state, and how many passes ran.
pub(crate) struct RetryOutcome {
    pub added_files: u64,
    pub added_bytes: u64,
    /// TREE_FIDELITY D9 (slice 3): the directories the retries made.
    pub added_directories: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the retries made.
    pub added_links: u64,
    /// TREE_FIDELITY D9 (slice 4, mend 1): what the retries' walks did not
    /// carry, by kind.
    pub added_not_carried: blit_core::not_carried::NotCarriedCounts,
    pub final_failures: PassFailures,
    pub passes_run: u32,
    /// cr-ssc6-4: true when any retry pass used the in-stream carrier.
    pub in_stream_carrier_used: bool,
    /// cr-ssc6-4: files the retry passes resumed block-wise, summed.
    pub files_resumed: u64,
    /// 2026-10-07 defect (b): the user pressed Ctrl-C during the retry
    /// wait or a retry pass. The retries stopped; `final_failures` is the
    /// state before the pass that was cut short.
    pub interrupted: bool,
    /// TRANSFER_RULINGS T2 (a later retry): the run carried the clashes of
    /// the run it retries into its report (`TransferArgs::retry_clashes`),
    /// so the final state is not the main pass's, whatever passes ran.
    pub carried: bool,
}

/// 2026-10-07 defect (b): what a run interrupted during its retries says
/// after its report, which names the files that did not land.
pub(crate) const INTERRUPTED_NOTE: &str =
    "blit: interrupted during the retries — the files listed \
     above did not land and were not retried further; re-run the same command to converge";

/// retry-wait-silent: what the record of a run interrupted during its
/// retries says — on its own, with no report above it: it kept "the files
/// listed above", and in `blit jobs list` nothing is listed above.
pub(crate) const INTERRUPTED_DETAIL: &str =
    "stopped by Ctrl-C during the retries; the files that had failed did not land and were not \
     tried again";

/// The exit code of a run interrupted during its retries (128 + SIGINT).
pub(crate) const INTERRUPTED_EXIT: u8 = 130;

impl RetryOutcome {
    /// TREE_FIDELITY D9 (slice 4, mend 1): what the retries did not carry,
    /// added to a wire summary's counts — the run's, as the main pass's
    /// are; the summary's sample of names stays the main pass's, so it is
    /// said to be cut (every name is in the run's log).
    fn fold_not_carried(
        &self,
        counts: &mut Vec<blit_core::generated::NotCarriedCount>,
        named_truncated: &mut bool,
    ) {
        if self.added_not_carried.is_empty() {
            return;
        }
        let mut all = blit_core::not_carried::NotCarriedCounts::from_wire(counts);
        all.add_all(&self.added_not_carried);
        *counts = all.to_wire();
        *named_truncated = true;
    }

    /// Fold the retries into a wire-shaped summary: files and bytes the
    /// retries landed are added once, and the failure report becomes the
    /// final state.
    pub(crate) fn fold_into_summary(&self, summary: &mut TransferSummary) {
        if self.passes_run == 0 && !self.carried {
            return;
        }
        summary.files_transferred = summary.files_transferred.saturating_add(self.added_files);
        summary.bytes_transferred = summary.bytes_transferred.saturating_add(self.added_bytes);
        summary.directories_made = summary
            .directories_made
            .saturating_add(self.added_directories);
        summary.links_made = summary.links_made.saturating_add(self.added_links);
        self.fold_not_carried(
            &mut summary.not_carried,
            &mut summary.not_carried_named_truncated,
        );
        summary.in_stream_carrier_used |= self.in_stream_carrier_used;
        summary.files_resumed = summary.files_resumed.saturating_add(self.files_resumed);
        self.final_failures.apply_to_summary(summary);
    }

    /// The delegated re-encode's shape of the same fold.
    pub(crate) fn fold_into_delegated(
        &self,
        summary: &mut blit_core::generated::DelegatedPullSummary,
    ) {
        if self.passes_run == 0 && !self.carried {
            return;
        }
        summary.files_transferred = summary.files_transferred.saturating_add(self.added_files);
        summary.bytes_transferred = summary.bytes_transferred.saturating_add(self.added_bytes);
        summary.directories_made = summary
            .directories_made
            .saturating_add(self.added_directories);
        summary.links_made = summary.links_made.saturating_add(self.added_links);
        self.fold_not_carried(
            &mut summary.not_carried,
            &mut summary.not_carried_named_truncated,
        );
        // The delegated summary names the carrier fact `tcp_fallback_used`
        // and carries no resume count (cr-ssc6-4 known gap: a delegated
        // retry's block-wise resumes are not reported).
        summary.tcp_fallback_used |= self.in_stream_carrier_used;
        summary.files_failed = self.final_failures.files_failed;
        // cr-ecm38-6: linked, as every report is (cr-ecm37-5). Unlinked, a
        // long name's reason was lost on reading the summary back. And
        // cr-ecm38-5: the withheld named beside the pass's own.
        let (failures, paths, raw, unread, directory) = self.final_failures.reported();
        summary.failures = blit_core::remote::transfer::sink::failures_to_report(
            &failures,
            &paths,
            &where_any(&raw),
        );
        summary.failed_paths = paths;
        summary.failed_paths_truncated = self.final_failures.failed_paths_truncated;
        summary.failed_paths_raw = where_any(&raw);
        summary.failed_paths_unread = marks_where_any(&unread);
        summary.failed_paths_kind = marks_where_any(&directory);
        summary.left_in_place_raw = self.final_failures.left_in_place_raw.clone();
        summary.left_in_place = self.final_failures.left_in_place.clone();
        summary.left_in_place_truncated = self.final_failures.left_in_place_truncated;
        summary.removed_incomplete = self.final_failures.removed_incomplete.clone();
        summary.removed_incomplete_truncated = self.final_failures.removed_incomplete_truncated;
        summary.removed_incomplete_raw = self.final_failures.removed_incomplete_raw.clone();
        let (clashes, cut) =
            blit_core::remote::transfer::sink::clashes_to_wire(&self.final_failures.clashes);
        summary.clashes = clashes;
        summary.clashes_truncated = self.final_failures.clashes_truncated || cut;
        summary.failed_paths_place =
            places_at(&self.final_failures.places, &summary.failed_paths, &raw);
    }
}

/// The pass loop, shared by every route. `run` executes one retry pass
/// with the prepared arguments (the retry-only set and the pass label
/// already threaded in) and returns that pass's result.
///
/// 2026-10-07 defect (b): Ctrl-C during the retry wait or a retry pass
/// stops the retries instead of killing the process, so the route still
/// prints the report of the pass that already ran — its deletions
/// included — and exits [`INTERRUPTED_EXIT`]. Once the handler has been
/// installed, a later Ctrl-C exits at once, as the default did.
pub(crate) async fn run_retry_passes<F, Fut>(
    args: &TransferArgs,
    main: PassFailures,
    run: F,
) -> Result<RetryOutcome>
where
    F: FnMut(TransferArgs) -> Fut,
    Fut: Future<Output = Result<PassResult>>,
{
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let interrupt = {
        let armed = std::sync::Arc::clone(&armed);
        async move {
            armed.store(true, std::sync::atomic::Ordering::Relaxed);
            if tokio::signal::ctrl_c().await.is_err() {
                // No handler could be installed: never interrupt.
                std::future::pending::<()>().await;
            }
            // failure-block-names-no-log-command: after the `^C` the
            // terminal echoed, on a line of its own.
            crate::output::after_interrupt();
        }
    };
    let outcome = run_retry_passes_until(args, main, run, interrupt).await;
    if armed.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::spawn(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(i32::from(INTERRUPTED_EXIT));
            }
        });
    }
    outcome
}

/// [`run_retry_passes`] with the interrupt as an input, so tests can
/// trigger it.
pub(crate) async fn run_retry_passes_until<F, Fut, I>(
    args: &TransferArgs,
    main: PassFailures,
    mut run: F,
    interrupt: I,
) -> Result<RetryOutcome>
where
    F: FnMut(TransferArgs) -> Fut,
    Fut: Future<Output = Result<PassResult>>,
    I: Future<Output = ()>,
{
    let mut interrupt = std::pin::pin!(interrupt);
    let mut interrupted = false;
    let mut current = main;
    // TRANSFER_RULINGS T2 (a later retry): a retry does not send the names
    // its run recorded as clashes; they are this run's failures from its
    // start, carried, never given to a pass.
    let carried = match &args.retry_clashes {
        Some(clashes) if !clashes.is_empty() => {
            current.carry_clashes(clashes);
            true
        }
        _ => false,
    };
    let mut added_files = 0u64;
    let mut added_bytes = 0u64;
    let mut added_directories = 0u64;
    let mut added_links = 0u64;
    let mut added_not_carried = blit_core::not_carried::NotCarriedCounts::default();
    let mut passes_run = 0u32;
    let mut in_stream_carrier_used = false;
    let mut files_resumed = 0u64;
    // A dry run writes nothing, so nothing it reported can converge by
    // retrying; the report stands as the first pass produced it.
    let retries = if args.dry_run { 0 } else { args.retries };
    for pass in 1..=retries {
        if current.files_failed == 0 {
            break;
        }
        // cr-win-1: a retry pass compares exactly as the main pass did —
        // a failed write never leaves a target that looks finished (the
        // sink removes it or holds it one byte off the source's size), so
        // the user's compare is trusted here as on any later run. The one
        // exception is --ignore-existing: a path whose failure left this
        // run's own incomplete copy at the destination exists there now,
        // and that copy is not one the user asked to keep — those paths
        // retry apart, as such (cr-ecm13-1: the end that writes copies to
        // one only if nothing stands there by then, and keeps and
        // reports a file that does). cr-rework-1: they come from the exact set the
        // destination sends beside the failed paths, never the capped
        // report; if even that set did not fit, the paths it does not
        // name cannot be classified — retried with the flag a leftover is
        // skipped and its failure cleared, retried without it a file the
        // user asked to keep is overwritten — so none of them is retried:
        // they stay reported as not retried.
        let (set, left, truncated) = current.pass_set(args.ignore_existing);
        if set.is_empty() {
            // cr-ecm35-7: no pass can start — no failed file could be named
            // for it (a name over the wire's budget, say) — so none of them
            // is retried, and the report says so by its count. Left, the
            // run counted the failures and said nothing of the retry it
            // could not make.
            if passes_run == 0 {
                current.unretried = current.files_failed;
            }
            break;
        }
        let total = retries;
        let n = set.len();
        let given = set.clone();
        // retry-wait-silent: a wait is said as it begins — how many files,
        // and in how long — not once it is over: a run at a terminal showed
        // nothing for the whole wait.
        // Through the line sink a live row keeps, as a warning is, so it
        // comes out whole beside the row.
        let wait = waited(args);
        if !args.json && wait > 0 {
            blit_core::stderr_log::route_line(&format!(
                "waiting {wait} s, then retrying {n} file(s) (pass {pass} of {total})"
            ));
        }
        tokio::select! {
            biased;
            () = interrupt.as_mut() => {
                interrupted = true;
                break;
            }
            () = wait_before_pass(args, pass) => {}
        }
        if !args.json {
            if truncated {
                eprintln!(
                    "retrying {n} of {} file(s) (pass {pass} of {total}) — the retry set was \
                     truncated to the named report; re-run to converge the rest",
                    current.files_failed
                );
            } else {
                eprintln!("retrying {n} file(s) (pass {pass} of {total})");
            }
        }
        blit_core::remote::instrumentation::record_retry_pass(u64::from(pass));
        let mut pass_args = args.clone();
        pass_args.retry_pass = Some((pass, total, n));
        // JOB_LOGS jl-2: each pass is a phase of the run's log.
        let pass_phase = format!("retry pass {pass} of {total}");
        if let Some(run) = &args.run {
            run.record(blit_core::job_log::EventBody::Phase {
                name: pass_phase.clone(),
                state: blit_core::job_log::PhaseState::Start,
            })
            .await;
        }
        // win-1: one heap allocation per pass keeps the pass's session
        // out of this loop's state and its caller's frame.
        let pass_run = async {
            if left.is_empty() {
                set.limit(&mut pass_args);
                Box::pin(run(pass_args)).await
            } else {
                let rest = set.difference(&left);
                let mut left_args = pass_args.clone();
                left.limit(&mut left_args);
                // cr-ecm12-2: said to be this run's own copies, with the
                // option still on. Run with it off, the pass replaced
                // whatever stood at these paths by then.
                left_args.retry_left = true;
                let mut result = Box::pin(run(left_args)).await?;
                if !rest.is_empty() {
                    rest.limit(&mut pass_args);
                    result.merge(Box::pin(run(pass_args)).await?);
                }
                Ok(result)
            }
        };
        // Dropping a pass cut short ends its session; the sink's guards
        // settle any record it had open.
        let result = tokio::select! {
            biased;
            () = interrupt.as_mut() => {
                interrupted = true;
                break;
            }
            result = pass_run => result?,
        };
        if let Some(run) = &args.run {
            run.record(blit_core::job_log::EventBody::Phase {
                name: pass_phase,
                state: blit_core::job_log::PhaseState::End,
            })
            .await;
        }
        added_files = added_files.saturating_add(result.files_transferred);
        added_bytes = added_bytes.saturating_add(result.bytes_transferred);
        added_directories = added_directories.saturating_add(result.directories_made);
        added_links = added_links.saturating_add(result.links_made);
        added_not_carried.add_all(&result.not_carried);
        in_stream_carrier_used |= result.in_stream_carrier_used;
        files_resumed = files_resumed.saturating_add(result.files_resumed);
        current = current.after_pass(&given, truncated, result.failures);
        passes_run = pass;
    }
    if passes_run > 0 {
        current.mark_retried();
    }
    Ok(RetryOutcome {
        added_files,
        added_bytes,
        added_directories,
        added_links,
        added_not_carried,
        final_failures: current,
        passes_run,
        in_stream_carrier_used,
        files_resumed,
        interrupted,
        carried,
    })
}

/// Honour `--retry-wait` before a pass. The requested wait is always
/// recorded to the diagnostics counter file (when one is installed);
/// the hidden diagnostics switch replaces the sleep itself so tests
/// never wait for real.
async fn wait_before_pass(args: &TransferArgs, _pass: u32) {
    blit_core::remote::instrumentation::record_retry_wait_seconds(args.retry_wait);
    match waited(args) {
        0 => {}
        seconds => tokio::time::sleep(Duration::from_secs(seconds)).await,
    }
}

/// How long the wait before a retry pass is, in seconds: `--retry-wait`,
/// or none under the hidden diagnostics switch.
fn waited(args: &TransferArgs) -> u64 {
    if args.diagnostics_no_retry_wait {
        0
    } else {
        args.retry_wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cr-ecm38-5: a failure withheld from the retry — a leftover not known
    /// under --ignore-existing — stays in the run's report by name, with its
    /// reason, counted as not retried, while the other is retried. Counted
    /// alone, it lost its name and reason.
    #[tokio::test]
    async fn a_withheld_failure_keeps_its_name_and_reason() {
        let mut a = args(1);
        a.ignore_existing = true;
        let mut main = failures(&["u.bin", "k.bin"]);
        main.failures[0].left_unknown = true;
        main.failures[0].reason = "not known".into();
        let out = run_retry_passes(&a, main, |pass_args| {
            assert_eq!(
                pass_args.retry_only,
                Some([PathBuf::from("k.bin")].into()),
                "only the other is given"
            );
            async move {
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 1,
                    bytes_transferred: 1,
                    failures: PassFailures::default(),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        let mut summary = TransferSummary::default();
        out.fold_into_summary(&mut summary);
        assert_eq!(summary.files_failed, 1);
        assert_eq!(out.final_failures.unretried, 1, "counted as not retried");
        assert_eq!(summary.failed_paths, ["u.bin"]);
        assert_eq!(summary.failures.len(), 1, "{:?}", summary.failures);
        assert_eq!(summary.failures[0].relative_path, "u.bin");
        assert_eq!(summary.failures[0].reason, "not known");
    }

    /// cr-ecm38-6: a delegated retry's report is linked to its exact names
    /// like any other, so a long name read back is that name, with its
    /// reason. Unlinked, the reason was lost on decoding.
    #[test]
    fn a_delegated_retry_links_its_report() {
        let long = format!("{}/name.bin", "d".repeat(4500));
        let out = RetryOutcome {
            added_not_carried: Default::default(),
            carried: false,
            added_files: 0,
            added_bytes: 0,
            final_failures: PassFailures {
                files_failed: 1,
                failures: vec![FileFailure {
                    relative_path: long.clone(),
                    reason: "source: missing".into(),
                    ..FileFailure::default()
                }],
                failed_paths: vec![long.clone()],
                failed_paths_raw: vec![Vec::new()],
                ..PassFailures::default()
            },
            passes_run: 1,
            in_stream_carrier_used: false,
            files_resumed: 0,
            interrupted: false,
            added_directories: 0,
            added_links: 0,
        };
        let mut delegated = blit_core::generated::DelegatedPullSummary::default();
        out.fold_into_delegated(&mut delegated);
        assert_eq!(delegated.failures[0].failed_path_at, 1);
        let read =
            blit_core::remote::transfer::delegated_summary::delegated_summary_failures(&delegated);
        assert_eq!(read[0].relative_path, long);
        assert_eq!(read[0].reason, "source: missing");
    }

    /// cr-ecm37-5: a failed-path list cut for size still names exactly every
    /// file it carries, and the pass is given them all; given the report's
    /// names alone, whose paths were shortened, it was given none.
    #[test]
    fn a_cut_list_gives_the_pass_every_name_it_carries() {
        let report = PassFailures {
            files_failed: 3,
            failures: vec![FileFailure {
                relative_path: "[truncated]…c".into(),
                reason: "r".into(),
                path_shortened: true,
                ..FileFailure::default()
            }],
            failed_paths: vec!["a".into(), "b".into()],
            failed_paths_raw: vec![Vec::new(), Vec::new()],
            failed_paths_truncated: true,
            ..PassFailures::default()
        };
        let (set, truncated) = report.retry_set();
        assert_eq!(set.text, [PathBuf::from("a"), PathBuf::from("b")].into());
        assert!(truncated);
    }

    /// cr-ecm37-5: the report written back onto the run's summary links each
    /// entry to its exact name in the list, so a reader of that summary has
    /// the name a shortened path stands for.
    #[test]
    fn the_final_summary_links_its_report() {
        let long = format!("{}/name.bin", "d".repeat(4600));
        let report = PassFailures {
            files_failed: 1,
            failures: vec![FileFailure {
                relative_path: long.clone(),
                reason: "r".into(),
                ..FileFailure::default()
            }],
            failed_paths: vec![long],
            failed_paths_raw: vec![Vec::new()],
            ..PassFailures::default()
        };
        let mut summary = TransferSummary::default();
        report.apply_to_summary(&mut summary);
        assert!(summary.failures[0].path_shortened);
        assert_eq!(summary.failures[0].failed_path_at, 1);
    }

    /// cr-ecm37-3: under --ignore-existing a failure that may or may not
    /// have left this run's copy is not retried — kept, the copy would stand
    /// as a file the user put there; overwritten, a file put there since
    /// would be lost — and the pass says it was not given all. Without the
    /// flag it is retried like any other.
    #[test]
    fn an_unknown_leftover_is_not_retried_under_ignore_existing() {
        let failure = |path: &str, unknown: bool| FileFailure {
            relative_path: path.into(),
            reason: "r".into(),
            left_unknown: unknown,
            ..FileFailure::default()
        };
        let report = PassFailures {
            files_failed: 2,
            failures: vec![failure("u.bin", true), failure("k.bin", false)],
            failed_paths: vec!["u.bin".into(), "k.bin".into()],
            failed_paths_raw: vec![Vec::new(), Vec::new()],
            ..PassFailures::default()
        };
        let (set, _, truncated) = report.pass_set(true);
        assert_eq!(set.text, [PathBuf::from("k.bin")].into());
        assert!(truncated);
        let (set, _, truncated) = report.pass_set(false);
        assert_eq!(set.len(), 2);
        assert!(!truncated);
    }

    /// cr-ecm12-2: whether a pass is one of plain `--ignore-existing` —
    /// `false` for the pass of this run's own incomplete copies, which
    /// says what they are (`retry_left`) so that a file standing at one
    /// of them is reported as well as kept (cr-ecm13-1). The option
    /// itself is never turned off: these passes ran without it, and
    /// replaced whatever stood at their paths.
    fn keeps_every_file(pass: &TransferArgs) -> bool {
        assert!(pass.ignore_existing, "the option stays on in every pass");
        !pass.retry_left
    }

    fn failure(path: &str) -> FileFailure {
        FileFailure {
            relative_path: path.to_string(),
            reason: "source: cannot open: boom".to_string(),
            raw_relative_path: None,
            left_in_place: false,
            path_shortened: false,
            left_unknown: false,
            unread: false,
            same_file_as: None,
            entry_kind: Default::default(),
            link_failure: blit_core::generated::LinkFailure::None,
        }
    }

    fn failures(paths: &[&str]) -> PassFailures {
        PassFailures {
            files_failed: paths.len() as u64,
            failures: paths.iter().map(|p| failure(p)).collect(),
            failed_paths: paths.iter().map(|p| p.to_string()).collect(),
            failed_paths_truncated: false,
            failed_paths_raw: vec![Vec::new(); paths.len()],
            left_in_place_raw: Vec::new(),
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            removed_incomplete: Vec::new(),
            removed_incomplete_truncated: false,
            removed_incomplete_raw: Vec::new(),
            unretried: 0,
            retried: false,
            withheld: Vec::new(),
            withheld_paths: Vec::new(),
            failed_paths_unread: Vec::new(),
            clashes: Vec::new(),
            clashes_truncated: false,
            places: HashMap::new(),
            failed_paths_kind: Vec::new(),
        }
    }

    fn args(retries: u32) -> TransferArgs {
        let mut args = TransferArgs::for_tests("src", "dst");
        args.retries = retries;
        args.retry_wait = 0;
        args
    }

    /// cr-r49-1: a pass is told which of its paths are entries the run's
    /// scan could not read — from the exact set, at their places, and from
    /// the report's own marks when the set was cut short — and is given
    /// every other as the exact path it is. It was given one kind only, and
    /// read every path whole.
    #[tokio::test]
    async fn a_pass_is_told_which_entries_the_scan_could_not_read() {
        let mut exact = failures(&["locked", "file"]);
        exact.failed_paths_unread = vec![true, false];
        let mut cut = failures(&["locked", "file"]);
        cut.failed_paths = Vec::new();
        cut.failed_paths_raw = Vec::new();
        cut.failed_paths_truncated = true;
        cut.failures[0].unread = true;
        for (what, main) in [("the exact set", exact), ("the report", cut)] {
            run_retry_passes(&args(1), main, |pass_args| {
                assert_eq!(
                    pass_args.retry_only,
                    Some([PathBuf::from("locked"), PathBuf::from("file")].into()),
                    "{what}"
                );
                assert_eq!(
                    pass_args.retry_unread,
                    Some([PathBuf::from("locked")].into()),
                    "{what}"
                );
                async move {
                    Ok(PassResult {
                        not_carried: Default::default(),
                        files_transferred: 2,
                        bytes_transferred: 2,
                        failures: PassFailures::default(),
                        in_stream_carrier_used: false,
                        files_resumed: 0,
                        directories_made: 0,
                        links_made: 0,
                    })
                }
            })
            .await
            .expect("loop");
        }
    }

    /// TRANSFER_RULINGS T2 (a later retry): the clashes a `jobs retry`'s run
    /// recorded are this run's failures from its start — never given to a
    /// pass, carried with both names, its place another name's — whether or
    /// not a pass runs; and every failed entry keeps the place the pass that
    /// last tried it found, into the summary at its path's place.
    #[tokio::test]
    async fn a_later_retry_carries_its_clashes_and_every_place() {
        use blit_core::claims::{place_from_wire, place_to_wire, EntryName, Place, SameFile};
        let clash = SameFile {
            name: EntryName::of("y.txt", None),
            other: EntryName::of("x.txt", None),
        };
        for retries in [0, 1] {
            let mut a = args(retries);
            a.retry_clashes = Some(vec![clash.clone()]);
            let mut main = failures(&["b"]);
            main.places
                .insert(("b".into(), Vec::new()), place_to_wire(Some(&Place::Empty)));
            let out = run_retry_passes(&a, main, |pass_args| {
                assert_eq!(
                    pass_args.retry_only,
                    Some([PathBuf::from("b")].into()),
                    "the clash is never given to a pass"
                );
                async move {
                    let mut next = failures(&["b"]);
                    next.places.insert(
                        ("b".into(), Vec::new()),
                        place_to_wire(Some(&Place::Own(Some((1, 2))))),
                    );
                    Ok(PassResult {
                        not_carried: Default::default(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        failures: next,
                        in_stream_carrier_used: false,
                        files_resumed: 0,
                        directories_made: 0,
                        links_made: 0,
                    })
                }
            })
            .await
            .expect("loop");
            let finals = &out.final_failures;
            assert_eq!(finals.files_failed, 2, "retries {retries}");
            assert_eq!(finals.clashes, vec![clash.clone()], "retries {retries}");
            assert!(finals
                .failures
                .iter()
                .any(|failure| failure.relative_path == "y.txt"
                    && failure.same_file_as == Some(EntryName::of("x.txt", None))));
            let mut summary = TransferSummary::default();
            out.fold_into_summary(&mut summary);
            assert_eq!(summary.files_failed, 2, "folded with no pass run too");
            let place_of = |path: &str| {
                let at = summary
                    .failed_paths
                    .iter()
                    .position(|failed| failed == path)
                    .unwrap_or_else(|| panic!("{path} in {:?}", summary.failed_paths));
                summary.failed_paths_place.get(at).and_then(place_from_wire)
            };
            assert_eq!(
                place_of("y.txt"),
                Some(Place::OtherName(EntryName::of("x.txt", None)))
            );
            assert_eq!(
                place_of("b"),
                Some(if retries == 0 {
                    Place::Empty
                } else {
                    Place::Own(Some((1, 2)))
                }),
                "retries {retries}: as the pass that last tried it found it"
            );
        }
    }

    /// TRANSFER_RULINGS T2 (a later retry): a retry has nothing left to send
    /// only when it was given no file to send and carries clashes — by those
    /// facts, never by what a summary says.
    #[test]
    fn a_retry_has_nothing_left_to_send_only_by_its_facts() {
        let clash = blit_core::claims::SameFile {
            name: blit_core::claims::EntryName::of("y.txt", None),
            other: blit_core::claims::EntryName::of("x.txt", None),
        };
        let mut a = args(0);
        assert_eq!(nothing_left_to_send(&a), None, "no retry");
        a.retry_only = Some(HashSet::new());
        assert_eq!(nothing_left_to_send(&a), None, "nothing sent, but no clash");
        a.retry_clashes = Some(vec![clash.clone(), clash]);
        assert_eq!(nothing_left_to_send(&a), Some(2));
        a.retry_only_raw = Some([b"z\xff".to_vec()].into());
        assert_eq!(nothing_left_to_send(&a), None, "a raw name is sent");
        a.retry_only_raw = None;
        a.retry_only = Some([PathBuf::from("b")].into());
        assert_eq!(nothing_left_to_send(&a), None, "a file is sent");
        assert!(nothing_left_line(2).starts_with("Nothing sent: every file left to retry (2)"));
    }

    /// cr-win-1: a retry pass compares like the main pass — the user's
    /// compare flags reach it unchanged.
    #[tokio::test]
    async fn a_retry_pass_keeps_the_users_compare() {
        let mut a = args(1);
        a.size_only = true;
        run_retry_passes(&a, failures(&["a"]), |pass_args| {
            assert!(pass_args.size_only && !pass_args.ignore_times && !pass_args.force);
            async move {
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 1,
                    bytes_transferred: 1,
                    failures: PassFailures::default(),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
    }

    fn clean(files: u64) -> PassResult {
        PassResult {
            not_carried: Default::default(),
            files_transferred: files,
            bytes_transferred: files * 5,
            failures: PassFailures::default(),
            in_stream_carrier_used: false,
            files_resumed: 0,
            directories_made: 0,
            links_made: 0,
        }
    }

    /// cr-ecm13-3: a failed name that is not text is asked for by its
    /// bytes, and by nothing else — the text it is held under is another
    /// name, and asking for that sent another file. From the exact set,
    /// from the named report where the set did not fit, and under
    /// `--ignore-existing` in the pass its own incomplete copy belongs to.
    #[tokio::test]
    async fn a_name_that_is_not_text_is_retried_by_its_bytes() {
        type Asked = Vec<(Vec<PathBuf>, Vec<Vec<u8>>, bool)>;
        async fn passes(a: &TransferArgs, main: PassFailures) -> Asked {
            let mut asked: Asked = Vec::new();
            run_retry_passes(a, main, |pass_args| {
                let mut text: Vec<PathBuf> = pass_args
                    .retry_only
                    .clone()
                    .expect("retry set")
                    .into_iter()
                    .collect();
                text.sort();
                let raw: Vec<Vec<u8>> = pass_args
                    .retry_only_raw
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                asked.push((text, raw, pass_args.retry_left));
                async move { Ok(clean(1)) }
            })
            .await
            .expect("loop");
            asked
        }
        let twins = || {
            let mut main = failures(&["plain", "dup\u{fffd}"]);
            main.failed_paths_raw = vec![Vec::new(), b"dup\xff".to_vec()];
            main.failures[1].raw_relative_path = Some(b"dup\xff".to_vec());
            main
        };
        let both = vec![(
            vec![PathBuf::from("plain")],
            vec![b"dup\xff".to_vec()],
            false,
        )];

        // The exact set.
        assert_eq!(passes(&args(1), twins()).await, both);
        // The named report, where the set did not fit.
        let mut capped = twins();
        capped.failed_paths.clear();
        capped.failed_paths_raw.clear();
        capped.failed_paths_truncated = true;
        assert_eq!(passes(&args(1), capped).await, both);
        // Its own incomplete copy, under --ignore-existing: apart, by bytes.
        let mut keeping = args(1);
        keeping.ignore_existing = true;
        let mut left = twins();
        left.left_in_place_raw = vec![b"dup\xff".to_vec()];
        assert_eq!(
            passes(&keeping, left).await,
            vec![
                (Vec::new(), vec![b"dup\xff".to_vec()], true),
                (vec![PathBuf::from("plain")], Vec::new(), false),
            ]
        );

        // And what a pass leaves goes back with its bytes.
        let mut again = failures(&["dup\u{fffd}"]);
        again.failed_paths_raw = vec![b"dup\xff".to_vec()];
        let out = run_retry_passes(&args(1), twins(), |_| {
            let again = again.clone();
            async move {
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 1,
                    bytes_transferred: 1,
                    failures: again,
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        let mut summary = TransferSummary::default();
        out.final_failures.apply_to_summary(&mut summary);
        assert_eq!(summary.failed_paths, ["dup\u{fffd}"]);
        assert_eq!(summary.failed_paths_raw, [b"dup\xff".to_vec()]);
    }

    /// cr-win-1 / cr-rework-1: under --ignore-existing, a path whose
    /// failure left this run's own incomplete copy at the destination
    /// retries with it off, in its own session; every other path keeps
    /// the user's flag, and the two results fold into one pass. The
    /// leftovers come from the exact set the destination sends — never
    /// the capped report, whose reasons here say nothing about them.
    #[tokio::test]
    async fn ignore_existing_retries_this_runs_own_leftovers_as_such() {
        let mut a = args(1);
        a.ignore_existing = true;
        let mut main = failures(&["left", "other"]);
        main.left_in_place = vec!["left".to_string()];
        let mut sessions: Vec<(Vec<PathBuf>, bool)> = Vec::new();
        let out = run_retry_passes(&a, main, |pass_args| {
            let mut set: Vec<PathBuf> = pass_args
                .retry_only
                .clone()
                .expect("retry set")
                .into_iter()
                .collect();
            set.sort();
            sessions.push((set, keeps_every_file(&pass_args)));
            async move { Ok(clean(1)) }
        })
        .await
        .expect("loop");
        assert_eq!(
            sessions,
            vec![
                (vec![PathBuf::from("left")], false),
                (vec![PathBuf::from("other")], true),
            ]
        );
        assert_eq!(out.passes_run, 1);
        assert_eq!(out.added_files, 2);
        assert_eq!(out.final_failures.files_failed, 0);

        // Without --ignore-existing nothing is split.
        let mut main = failures(&["left", "other"]);
        main.left_in_place = vec!["left".to_string()];
        let mut calls = 0;
        run_retry_passes(&args(1), main, |_| {
            calls += 1;
            async move { Ok(clean(2)) }
        })
        .await
        .expect("loop");
        assert_eq!(calls, 1);
    }

    /// cr-rework-1: every route's summary hands the loop the exact
    /// left-in-place set and its truncation flag.
    #[test]
    fn every_route_carries_the_left_in_place_set() {
        let wire = TransferSummary {
            files_failed: 1,
            failed_paths: vec!["a".into()],
            left_in_place: vec!["a".into()],
            left_in_place_truncated: true,
            removed_incomplete: vec!["a".into()],
            removed_incomplete_truncated: true,
            ..TransferSummary::default()
        };
        let from_wire = PassFailures::from_summary(&wire);
        assert_eq!(from_wire.left_in_place, vec!["a".to_string()]);
        assert!(from_wire.left_in_place_truncated);
        assert_eq!(from_wire.removed_incomplete, vec!["a".to_string()]);
        assert!(from_wire.removed_incomplete_truncated);

        let local = LocalMirrorSummary {
            files_failed: 1,
            failed_paths: vec!["a".into()],
            left_in_place: vec!["a".into()],
            left_in_place_truncated: true,
            removed_incomplete: vec!["a".into()],
            removed_incomplete_truncated: true,
            ..LocalMirrorSummary::default()
        };
        let from_local = PassFailures::from_local(&local);
        assert_eq!(from_local.left_in_place, vec!["a".to_string()]);
        assert!(from_local.left_in_place_truncated);
        assert_eq!(from_local.removed_incomplete, vec!["a".to_string()]);
        assert!(from_local.removed_incomplete_truncated);

        let endpoint = blit_core::remote::RemoteEndpoint::parse("host:/m/").expect("endpoint");
        let delegated = DelegatedPullOutcome {
            summary: blit_core::remote::transfer::delegated_summary::delegated_summary_from_session(
                &wire,
                String::new(),
            ),
            src: endpoint.clone(),
            dst: endpoint,
        };
        let from_delegated = PassFailures::from_delegated(&delegated);
        assert_eq!(from_delegated.left_in_place, vec!["a".to_string()]);
        assert!(from_delegated.left_in_place_truncated);
        assert_eq!(from_delegated.removed_incomplete, vec!["a".to_string()]);
        assert!(from_delegated.removed_incomplete_truncated);
    }

    /// cr-rework-2: a leftover stays classified while its path keeps
    /// failing. The main pass leaves the copy; retry 1 fails on the source
    /// side, so its report names no leftover; retry 2 must still re-send
    /// the path with --ignore-existing off, or it would skip the copy still
    /// there and clear the failure.
    #[tokio::test]
    async fn a_leftover_stays_classified_through_a_source_side_retry_failure() {
        let mut a = args(2);
        a.ignore_existing = true;
        let mut main = failures(&["left"]);
        main.left_in_place = vec!["left".to_string()];
        let mut sessions: Vec<bool> = Vec::new();
        let out = run_retry_passes(&a, main, |pass_args| {
            sessions.push(keeps_every_file(&pass_args));
            let pass = sessions.len();
            async move {
                if pass == 1 {
                    Ok(PassResult {
                        not_carried: Default::default(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        failures: failures(&["left"]),
                        in_stream_carrier_used: false,
                        files_resumed: 0,
                        directories_made: 0,
                        links_made: 0,
                    })
                } else {
                    Ok(clean(1))
                }
            }
        })
        .await
        .expect("loop");
        assert_eq!(
            sessions,
            vec![false, false],
            "both retries re-send the leftover as this run's own copy"
        );
        assert_eq!(out.passes_run, 2);
        assert_eq!(out.final_failures.files_failed, 0);
    }

    /// manifest-key-display-text: a leftover is carried by its exact name.
    /// A text name's leftover whose name landed on the pass is not kept by
    /// its twin of bytes, of the same text, still failing; and a leftover
    /// of a name that is not text, still failing, that the pass removed by
    /// its bytes is no longer this run's own copy. By the text alone, the
    /// first was kept and the second carried on.
    #[test]
    fn a_leftover_is_carried_by_its_exact_name() {
        let text = "dup\u{FFFD}";
        let given = RetrySet {
            text: [PathBuf::from(text)].into(),
            raw: [b"dup\xff".to_vec()].into(),
            ..RetrySet::default()
        };
        // The text name's copy was left; on the pass it landed, and only
        // its twin of bytes still fails.
        let mut before = failures(&[text, text]);
        before.failed_paths_raw = vec![Vec::new(), b"dup\xff".to_vec()];
        before.left_in_place = vec![text.to_string()];
        let mut next = failures(&[text]);
        next.failed_paths_raw = vec![b"dup\xff".to_vec()];
        let after = before.after_pass(&given, false, next);
        assert!(
            after.left_in_place.is_empty(),
            "the text name landed: no leftover of it is kept by its twin: {:?}",
            after.left_in_place
        );
        // The twin's copy was left; the pass removed it, by its bytes.
        let mut before = failures(&[text]);
        before.failed_paths_raw = vec![b"dup\xff".to_vec()];
        before.left_in_place_raw = vec![b"dup\xff".to_vec()];
        let mut next = failures(&[text]);
        next.failed_paths_raw = vec![b"dup\xff".to_vec()];
        next.removed_incomplete_raw = vec![b"dup\xff".to_vec()];
        let after = before.after_pass(&given, false, next);
        assert!(
            after.left_in_place_raw.is_empty(),
            "removed by its bytes, it is this run's copy no longer: {:?}",
            after.left_in_place_raw
        );
    }

    /// cr-rework-3: once a retry positively removed this run's leftover,
    /// the path is an ordinary failure. Retry 1 touches the copy, fails on
    /// the source side and removes it; retry 2 runs the path WITH
    /// --ignore-existing, so a file another process created there during
    /// the wait is kept, not overwritten.
    #[tokio::test]
    async fn a_leftover_the_retry_removed_is_no_longer_classified() {
        let mut a = args(2);
        a.ignore_existing = true;
        let mut main = failures(&["left"]);
        main.left_in_place = vec!["left".to_string()];
        let mut sessions: Vec<bool> = Vec::new();
        run_retry_passes(&a, main, |pass_args| {
            sessions.push(keeps_every_file(&pass_args));
            let pass = sessions.len();
            async move {
                if pass == 1 {
                    let mut failed = failures(&["left"]);
                    failed.removed_incomplete = vec!["left".to_string()];
                    Ok(PassResult {
                        not_carried: Default::default(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        failures: failed,
                        in_stream_carrier_used: false,
                        files_resumed: 0,
                        directories_made: 0,
                        links_made: 0,
                    })
                } else {
                    Ok(clean(0))
                }
            }
        })
        .await
        .expect("loop");
        assert_eq!(
            sessions,
            vec![false, true],
            "retry 2 no longer lists it as the run's own once the copy is gone"
        );
    }

    /// cr-rework-3: if the removed set did not fit, a prior leftover it
    /// does not name may or may not still be there — retried under
    /// --ignore-existing it could be a skipped leftover cleared to exit 0,
    /// retried without it a newly created file overwritten — so it is not
    /// retried at all and stays failed.
    #[tokio::test]
    async fn an_ambiguous_leftover_is_not_retried_under_ignore_existing() {
        let mut a = args(2);
        a.ignore_existing = true;
        let mut main = failures(&["left"]);
        main.left_in_place = vec!["left".to_string()];
        let mut sessions: Vec<bool> = Vec::new();
        let out = run_retry_passes(&a, main, |pass_args| {
            sessions.push(keeps_every_file(&pass_args));
            async move {
                let mut failed = failures(&["left"]);
                failed.removed_incomplete_truncated = true;
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 0,
                    bytes_transferred: 0,
                    failures: failed,
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(
            sessions,
            vec![false],
            "no second pass for the ambiguous path"
        );
        assert_eq!(out.final_failures.files_failed, 1, "it stays failed");
    }

    /// cr-rework-1: more leftovers than the 64-entry named report holds —
    /// the 65th is still recognised, because the set is exact.
    #[tokio::test]
    async fn leftovers_past_the_named_report_cap_are_still_recognised() {
        let names: Vec<String> = (0..70).map(|i| format!("f{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut main = failures(&refs);
        main.failures.truncate(64);
        main.left_in_place = names.clone();
        let mut a = args(1);
        a.ignore_existing = true;
        let mut sessions: Vec<(usize, bool)> = Vec::new();
        run_retry_passes(&a, main, |pass_args| {
            let n = pass_args.retry_only.as_ref().expect("retry set").len();
            sessions.push((n, keeps_every_file(&pass_args)));
            async move { Ok(clean(n as u64)) }
        })
        .await
        .expect("loop");
        assert_eq!(
            sessions,
            vec![(70, false)],
            "all 70 leftovers retry as the run's own copies"
        );
    }

    /// cr-rework-1: when even the exact set did not fit, the paths it does
    /// not name cannot be classified, so none of them is retried under
    /// --ignore-existing: the known leftovers retry, the rest stay failed
    /// and reported as not retried — never cleared by a skip.
    #[tokio::test]
    async fn an_unclassifiable_remainder_is_not_retried_under_ignore_existing() {
        let mut main = failures(&["known", "u1", "u2"]);
        main.left_in_place = vec!["known".to_string()];
        main.left_in_place_truncated = true;
        let mut a = args(1);
        a.ignore_existing = true;
        let mut sessions: Vec<(Vec<PathBuf>, bool)> = Vec::new();
        let out = run_retry_passes(&a, main, |pass_args| {
            let mut set: Vec<PathBuf> = pass_args
                .retry_only
                .clone()
                .expect("retry set")
                .into_iter()
                .collect();
            set.sort();
            sessions.push((set, keeps_every_file(&pass_args)));
            async move { Ok(clean(1)) }
        })
        .await
        .expect("loop");
        assert_eq!(sessions, vec![(vec![PathBuf::from("known")], false)]);
        assert_eq!(
            out.final_failures.files_failed, 2,
            "the unclassified two stay failed"
        );
        assert_eq!(
            out.final_failures.unretried, 2,
            "reported as not retried, by count (cr-ecm34-7)"
        );
    }

    /// 2026-10-07 defect (b): Ctrl-C during the retry wait stops the
    /// retries before any pass; the first pass's failures stand. The wait
    /// is an hour, so only an interrupt that cuts the wait itself short
    /// returns in time.
    #[tokio::test]
    async fn an_interrupt_during_the_wait_stops_the_retries() {
        let mut a = args(2);
        a.retry_wait = 3600;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_retry_passes_until(
                &a,
                failures(&["a"]),
                |_| async { panic!("no retry pass may start once interrupted") },
                std::future::ready(()),
            ),
        )
        .await
        .expect("the interrupt cuts the hour-long wait short")
        .expect("loop");
        assert!(out.interrupted);
        assert_eq!(out.passes_run, 0);
        assert_eq!(out.final_failures.files_failed, 1);
        assert_eq!(out.final_failures.failures[0].relative_path, "a");
    }

    /// 2026-10-07 defect (b): Ctrl-C during a retry pass cuts it short;
    /// the report is the state before that pass.
    #[tokio::test]
    async fn an_interrupt_during_a_pass_stops_the_retries() {
        let out = run_retry_passes_until(
            &args(2),
            failures(&["a", "b"]),
            |_| async { std::future::pending::<Result<PassResult>>().await },
            tokio::time::sleep(std::time::Duration::from_millis(20)),
        )
        .await
        .expect("loop");
        assert!(out.interrupted);
        assert_eq!(out.passes_run, 0, "the cut-short pass does not count");
        assert_eq!(out.final_failures.files_failed, 2);
    }

    #[tokio::test]
    async fn retries_stop_early_when_a_pass_ends_clean() {
        let mut calls = 0u32;
        let out = run_retry_passes(&args(3), failures(&["a", "b"]), |pass_args| {
            calls += 1;
            let set = pass_args.retry_only.clone().expect("retry set");
            async move {
                assert_eq!(set.len(), 2);
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 2,
                    bytes_transferred: 10,
                    failures: PassFailures::default(),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(calls, 1, "a clean pass ends the loop");
        assert_eq!(out.passes_run, 1);
        assert_eq!(out.added_files, 2);
        assert_eq!(out.final_failures.files_failed, 0);
    }

    #[tokio::test]
    async fn retries_are_bounded_and_survivors_are_marked() {
        let mut calls = 0u32;
        let out = run_retry_passes(&args(2), failures(&["a"]), |pass_args| {
            calls += 1;
            assert_eq!(pass_args.retry_pass, Some((calls, 2, 1)));
            async move {
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 0,
                    bytes_transferred: 0,
                    failures: failures(&["a"]),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(calls, 2, "--retries bounds the passes");
        assert_eq!(out.passes_run, 2);
        assert_eq!(out.final_failures.files_failed, 1);
        assert!(out.final_failures.failures[0]
            .reason
            .ends_with(RETRIED_SUFFIX));
    }

    /// D-2026-11-24-1: a failure that survived a retry is marked so by the
    /// report's flag, never by its words: one whose reason already ends as
    /// a marked one does — its file's name ends so — is marked all the
    /// same, and a report is marked once however often it is asked.
    #[tokio::test]
    async fn a_retried_failure_is_marked_by_the_report_not_its_words() {
        let name = format!("a{RETRIED_SUFFIX}");
        let out = run_retry_passes(&args(1), failures(&[name.as_str()]), |_| {
            let name = name.clone();
            async move {
                let mut failed = failures(&[name.as_str()]);
                failed.failures[0].reason = format!("source: cannot open {name}");
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 0,
                    bytes_transferred: 0,
                    failures: failed,
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        let mut report = out.final_failures;
        assert!(report.retried);
        let marked = format!("source: cannot open {name}{RETRIED_SUFFIX}");
        assert_eq!(report.failures[0].reason, marked);
        report.mark_retried();
        assert_eq!(report.failures[0].reason, marked, "marked once");
    }

    /// cr-ecm35-7: a retry that cannot start — its one failed file named
    /// nowhere the retry can read — runs no pass, and counts that file as
    /// not retried. It was counted failed, and not retried by nothing.
    #[tokio::test]
    async fn a_retry_that_cannot_start_counts_its_failures_as_not_retried() {
        let mut main = PassFailures {
            files_failed: 1,
            failed_paths_truncated: true,
            ..PassFailures::default()
        };
        main.unretried = 0;
        let out = run_retry_passes(&args(1), main, |_| async {
            unreachable!("no pass can start without a name")
        })
        .await
        .expect("loop");
        assert_eq!(out.passes_run, 0);
        assert_eq!(out.final_failures.files_failed, 1);
        assert_eq!(out.final_failures.unretried, 1, "{:?}", out.final_failures);
    }

    #[tokio::test]
    async fn zero_retries_or_zero_failures_run_nothing() {
        let mut calls = 0u32;
        let out = run_retry_passes(&args(0), failures(&["a"]), |_| {
            calls += 1;
            async { unreachable!("no pass with --retries 0") }
        })
        .await
        .expect("loop");
        assert_eq!((calls, out.passes_run), (0, 0));
        assert_eq!(out.final_failures.files_failed, 1);
        assert!(
            !out.final_failures.failures[0]
                .reason
                .ends_with(RETRIED_SUFFIX),
            "nothing was retried, so nothing is marked"
        );
        assert!(!out.final_failures.retried);
        let out = run_retry_passes(&args(3), PassFailures::default(), |_| {
            calls += 1;
            async { unreachable!("no pass without failures") }
        })
        .await
        .expect("loop");
        assert_eq!((calls, out.passes_run), (0, 0));
    }

    #[tokio::test]
    async fn a_truncated_set_retries_the_named_report_only() {
        let mut main = failures(&["a", "b"]);
        main.failed_paths.clear();
        main.failed_paths_truncated = true;
        main.files_failed = 5; // three more than the report names
        let out = run_retry_passes(&args(1), main, |pass_args| {
            let set = pass_args.retry_only.clone().expect("retry set");
            async move {
                assert_eq!(set.len(), 2, "only the named report is retried");
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 2,
                    bytes_transferred: 0,
                    failures: PassFailures::default(),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(out.passes_run, 1);
        // cr-ssc6-1: the three failures the report could not name were
        // never retried, so they are still failed — counted, and enough for
        // the move gate to refuse. cr-ecm34-7: a count, not a failure of a
        // made-up name.
        assert_eq!(out.final_failures.files_failed, 3);
        assert_eq!(out.final_failures.unretried, 3);
        assert!(
            out.final_failures.failures.is_empty(),
            "no synthesized entry: {:?}",
            out.final_failures.failures
        );
        assert!(
            blit_core::transfers::failures::refuse_source_delete_on_failures(
                "src",
                out.final_failures.files_failed,
                &out.final_failures.failures,
                &out.final_failures.clashes,
            )
            .is_err(),
            "a move must refuse while unretried failures remain"
        );
    }

    /// cr-ssc6-1: a pass that reports fewer failures than it was given
    /// has positively accounted for the rest (the scoped scan names what
    /// it could not enumerate); nothing unnamed is invented for a
    /// complete set, and a truncated remainder survives a clean pass.
    #[tokio::test]
    async fn unretried_remainder_survives_a_clean_pass_only_when_truncated() {
        let out = run_retry_passes(&args(1), failures(&["a", "b"]), |_| async {
            Ok(PassResult {
                not_carried: Default::default(),
                files_transferred: 1,
                bytes_transferred: 0,
                failures: failures(&["b"]),
                in_stream_carrier_used: false,
                files_resumed: 0,
                directories_made: 0,
                links_made: 0,
            })
        })
        .await
        .expect("loop");
        assert_eq!(out.final_failures.files_failed, 1);
        assert_eq!(out.final_failures.unretried, 0);
        assert_eq!(out.final_failures.failures.len(), 1);
    }

    /// cr-ssc6-3: a detached run with retries requested says once that
    /// none will be applied; `--retries 0` (the opt-out) and attached
    /// runs say nothing.
    #[test]
    fn a_detached_run_with_retries_is_told_none_apply() {
        let mut a = args(2);
        a.detach = true;
        let notice = detach_retry_notice(&a).expect("notice");
        assert!(notice.contains("not applied to detached jobs"), "{notice}");
        assert!(notice.contains("--retries 2 ignored"), "{notice}");
        a.retries = 0;
        assert!(
            detach_retry_notice(&a).is_none(),
            "--retries 0 is the opt-out"
        );
        let mut attached = args(2);
        attached.detach = false;
        assert!(detach_retry_notice(&attached).is_none());
    }

    /// cr-ssc6-4: a retry pass that rode the in-stream carrier or resumed
    /// block-wise is reported in the final summary (OR / sum), not lost
    /// with the pass.
    #[tokio::test]
    async fn retry_passes_carry_carrier_and_resume_facts_into_the_summary() {
        let out = run_retry_passes(&args(2), failures(&["a", "b"]), |pass_args| {
            let pass = pass_args.retry_pass.map(|(k, _, _)| k).unwrap_or(0);
            async move {
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 1,
                    bytes_transferred: 0,
                    failures: if pass == 1 {
                        failures(&["b"])
                    } else {
                        PassFailures::default()
                    },
                    in_stream_carrier_used: pass == 2,
                    files_resumed: 1,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(out.passes_run, 2);
        let mut summary = TransferSummary::default();
        out.fold_into_summary(&mut summary);
        assert!(
            summary.in_stream_carrier_used,
            "one pass used the in-stream carrier"
        );
        assert_eq!(
            summary.files_resumed, 2,
            "resumed files are summed across passes"
        );
        let mut delegated = blit_core::generated::DelegatedPullSummary::default();
        out.fold_into_delegated(&mut delegated);
        assert!(
            delegated.tcp_fallback_used,
            "the delegated summary's carrier fact"
        );
    }

    #[tokio::test]
    async fn a_dry_run_never_retries() {
        let mut a = args(3);
        a.dry_run = true;
        let out = run_retry_passes(&a, failures(&["a"]), |_| async {
            unreachable!("dry run retries nothing")
        })
        .await
        .expect("loop");
        assert_eq!(out.passes_run, 0);
    }
}

/// cr-fix2-2: a pass whose failure count exceeds the paths it names has
/// failures no retry can be given; they are carried as unretried and
/// survive a later clean pass, and the move gate refuses on them.
#[cfg(test)]
mod cr_fix2_2_tests {
    use super::*;

    #[tokio::test]
    async fn counted_but_unnamed_failures_survive_a_clean_retry_pass() {
        // The shape an older sender produced: one named path, three
        // counted failures, and the set NOT flagged truncated because
        // the one name fit the wire budget.
        let main = PassFailures {
            left_in_place_raw: Vec::new(),
            failed_paths_raw: Vec::new(),
            files_failed: 3,
            failures: vec![FileFailure {
                relative_path: "a".to_string(),
                reason: "source: missing at retry".to_string(),
                raw_relative_path: None,
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                unread: false,
                same_file_as: None,
                entry_kind: Default::default(),
                link_failure: blit_core::generated::LinkFailure::None,
            }],
            failed_paths: vec!["a".to_string()],
            failed_paths_truncated: false,
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            removed_incomplete: Vec::new(),
            removed_incomplete_truncated: false,
            removed_incomplete_raw: Vec::new(),
            unretried: 0,
            retried: false,
            withheld: Vec::new(),
            withheld_paths: Vec::new(),
            failed_paths_unread: Vec::new(),
            clashes: Vec::new(),
            clashes_truncated: false,
            places: HashMap::new(),
            failed_paths_kind: Vec::new(),
        };
        let mut args = TransferArgs::for_tests("src", "dst");
        args.retries = 2;
        args.retry_wait = 0;
        let mut given: Vec<usize> = Vec::new();
        let out = run_retry_passes(&args, main, |pass_args| {
            given.push(pass_args.retry_only.as_ref().map_or(0, |s| s.len()));
            async move {
                // The named file converges; nothing else was given.
                Ok(PassResult {
                    not_carried: Default::default(),
                    files_transferred: 1,
                    bytes_transferred: 0,
                    failures: PassFailures::default(),
                    in_stream_carrier_used: false,
                    files_resumed: 0,
                    directories_made: 0,
                    links_made: 0,
                })
            }
        })
        .await
        .expect("loop");
        assert_eq!(given, vec![1], "only the named path was retried, once");
        assert_eq!(
            out.final_failures.unretried, 2,
            "the two unnamed failures were never retried: {:?}",
            out.final_failures
        );
        assert_eq!(out.final_failures.files_failed, 2);
        assert!(
            out.final_failures.failures.is_empty(),
            "a count, not a failure of a made-up name (cr-ecm34-7): {:?}",
            out.final_failures.failures
        );
        assert!(
            blit_core::transfers::failures::refuse_source_delete_on_failures(
                "src",
                out.final_failures.files_failed,
                &out.final_failures.failures,
                &out.final_failures.clashes,
            )
            .is_err(),
            "a move must refuse while unretried failures remain"
        );
    }
}
