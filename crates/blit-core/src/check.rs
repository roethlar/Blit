//! `blit check` — read-only tree comparison.
//!
//! Walks both source and destination trees with the same
//! `FileFilter` the transfer commands use, then classifies each
//! file — and, TREE_FIDELITY D11 (slice 3), each directory a transfer
//! carries ([`crate::enumeration::CarriedDirectories`], the empty ones too),
//! by its presence:
//!   - matching        : same relative path, same size+mtime (or hash)
//!   - differing       : same relative path, content differs — or a file on
//!     one side and a directory on the other ("type mismatch")
//!   - missing-on-dest : source has it, destination doesn't
//!   - missing-on-src  : destination has it, source has nothing at its path
//!     (skipped with `one_way`)
//!   - errors          : I/O failure during comparison, and each entry
//!     either walk could not read (a directory it could not list, an entry
//!     it could not look at); what lies under one is neither compared nor
//!     missing
//!
//! Moved from `crates/blit-cli/src/check.rs` in A.0. Filter
//! construction (`build_filter_from_inputs` etc.) still lives in
//! `crate::transfers::mod` in the CLI; the CLI builds the
//! `FileFilter` and hands it to `compare_trees`. Tests that
//! exercise the algorithm directly travel with the function.
//!
//! `compare_trees` is `pub` (was `pub(crate)`) because it's now
//! consumed across a crate boundary. The TUI's future F4 Verify
//! pane will consume the same function with the same shape.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::checksum::{hash_file, ChecksumType};
use crate::enumeration::{
    EntryKind, EnumeratedEntry, EnumerationOutcome, FileEnumerator, SuppressedScanError,
};
use crate::fs_enum::FileFilter;
use crate::manifest::{compare_file, needs_checksums, CompareMode, FileFacts, FileStatus};
use crate::remote::transfer::source::Unreadable;
use eyre::{bail, Context, Result};
use serde::Serialize;

use crate::display::format_bytes;

/// One source/destination file that differs. `reason` is the
/// human-readable explanation — pre-A.0 the CLI's `--json`
/// output emitted this verbatim; A.0 preserves the string shape
/// (size strings use the same `format_bytes` formatter).
#[derive(Debug, Clone, Serialize)]
pub struct DiffEntry {
    pub path: String,
    pub reason: String,
    pub src_size: u64,
    pub dst_size: u64,
}

/// Aggregated result of a `compare_trees` call.
#[derive(Debug, Default, Serialize)]
pub struct CheckResult {
    pub matching: usize,
    pub differing: Vec<DiffEntry>,
    pub missing_on_src: Vec<String>,
    pub missing_on_dest: Vec<String>,
    /// Each entry that could not be compared, by its path, with why — for
    /// people. check-unread-dir-silent: an entry a walk could not read is
    /// one, its reason naming the side (`locked`, `source: cannot read this
    /// directory: …`); nothing under it is in any other list.
    pub errors: Vec<(String, String)>,
}

/// The side of the comparison a walk read.
#[derive(Clone, Copy)]
enum Side {
    Source,
    Destination,
}

impl Side {
    fn noun(self) -> &'static str {
        match self {
            Side::Source => "source",
            Side::Destination => "destination",
        }
    }
}

/// check-unread-dir-silent: one thing a side's walk could not read — a
/// directory it could not list, an entry it could not look at — taken from
/// the walk's own record ([`SuppressedScanError`]), read as a transfer's scan
/// reads it ([`Unreadable::of_walk_error`]).
struct Unread {
    /// The entry, below the side's root: on that side it and everything
    /// under it were not seen. `None` when the walk could not say where
    /// (`UnreadableKind::Unplaced`): nothing on that side was seen whole.
    below: Option<PathBuf>,
    /// The error as reported: its path, and why, the side named.
    reported: (String, String),
}

impl Unread {
    fn of(error: &SuppressedScanError, side: Side) -> Self {
        let unreadable = Unreadable::of_walk_error(error, "tree");
        let shown = match &error.relative_path {
            Some(below) => below.to_string_lossy().into_owned(),
            None => unreadable.path,
        };
        Self {
            below: error.relative_path.clone(),
            reported: (shown, format!("{}: {}", side.noun(), unreadable.reason)),
        }
    }

    /// Whether a file at `rel` would have been seen on this side: not when
    /// it is this entry or below it — by its path's components, exactly.
    fn hides(&self, rel: &Path) -> bool {
        self.below
            .as_deref()
            .is_none_or(|below| rel.starts_with(below))
    }
}

/// Compare two local trees with the supplied filter. Synchronous;
/// callers that want to keep the async runtime free should drop
/// this on `spawn_blocking` (the CLI does).
///
/// A source that is one file is one entry, by its name: compared with the
/// destination when that is a file, and with the file of its name in it
/// when it is a directory. A source that is a directory and a destination
/// that is not is refused (check-file-dir-empty-name).
pub fn compare_trees(
    src_root: &Path,
    dst_root: &Path,
    use_checksum: bool,
    one_way: bool,
    filter: FileFilter,
) -> Result<CheckResult> {
    // Ledger F107 (`tf-5m`): the operands read as `copy` reads them.
    #[cfg(unix)]
    if crate::rooted::RootLink::as_typed(src_root) == crate::rooted::RootLink::Itself
        && std::fs::symlink_metadata(src_root).is_ok_and(|found| found.file_type().is_symlink())
    {
        return compare_a_link_operand(src_root, dst_root);
    }
    compare_trees_of(src_root, dst_root, use_checksum, one_way, filter, None)
}

/// LIST_JOBS (`check --files-from`): [`compare_trees`] of a list's entries —
/// each side read as a list's job reads its source: the entries alone, each
/// reached beneath its root as what it was when the list was resolved, a
/// listed folder with everything in it. An entry the source no longer holds
/// as what it was is the source's error, said by its number (exit 2); one the
/// destination lacks is missing there, as in any check.
pub fn compare_selection(
    src_root: &Path,
    dst_root: &Path,
    use_checksum: bool,
    one_way: bool,
    filter: FileFilter,
    entries: &[crate::list_jobs::RunEntry],
) -> Result<CheckResult> {
    compare_trees_of(
        src_root,
        dst_root,
        use_checksum,
        one_way,
        filter,
        Some(entries),
    )
}

fn compare_trees_of(
    src_root: &Path,
    dst_root: &Path,
    use_checksum: bool,
    one_way: bool,
    filter: FileFilter,
    selection: Option<&[crate::list_jobs::RunEntry]>,
) -> Result<CheckResult> {
    // LIST_JOBS slice 2: a list's lines are not read over a walk — a list is
    // resolved into entries (`compare_selection`); a retry's exact paths are
    // the only list a filter holds.
    if filter.files_from.is_some() && !filter.files_from_exact {
        return Err(eyre::Report::new(crate::transfer_session::ListLinesRefusal));
    }
    // cr-ecm10-4: a source that is ONE FILE is one entry, named by the
    // source's name whatever the destination file is called — as the
    // copy that made the destination named it. Each side was asked about
    // under its own name, so `check` of `Report.txt` against `Saved.bin`
    // with `Report.txt` listed found the source's file and no
    // destination: "Missing on destination", after a copy that had
    // succeeded.
    // LIST_JOBS, TREE_FIDELITY D3 (`tf-5e`): under a list, a source that is
    // one entry and no folder is what its resolution found it to be — a
    // file, or a link typed with nothing after its name (the link itself,
    // which `copy` puts at the destination under the link's name).
    let listed_root = |was: crate::list_jobs::Was| {
        selection.is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.names.is_empty() && entry.was == was)
        })
    };
    let listed_link = listed_root(crate::list_jobs::Was::Link);
    let source_name =
        (listed_link || listed_root(crate::list_jobs::Was::File) || src_root.is_file())
            .then(|| src_root.file_name().map(std::ffi::OsString::from))
            .flatten();
    // check-file-dir-empty-name: a directory is compared with a directory
    // only — no copy puts one where a file is — and is refused before
    // anything is read. It was compared with the file as with a tree whose
    // one entry had no name: missing on the source, `- ` and nothing after.
    if source_name.is_none() && src_root.is_dir() && !dst_root.is_dir() {
        bail!(
            "the source {} is a directory and the destination {} is not: \
             give a directory to compare it with",
            src_root.display(),
            dst_root.display()
        );
    }
    // check-file-dir-empty-name: a file compared with a directory is
    // compared with the file of its name in it, where `blit copy FILE DIR`
    // puts it, with a slash after DIR or none. The directory was read as a
    // tree, and the file listed as missing in it under no name.
    let in_directory;
    let dst_root = match &source_name {
        Some(name) if dst_root.is_dir() => {
            in_directory = dst_root.join(name);
            in_directory.as_path()
        }
        _ => dst_root,
    };
    // The one entry of a file source is shown by the source's name: its
    // path below the root is empty.
    let shown = |rel: &Path| -> String {
        match &source_name {
            Some(name) if rel.as_os_str().is_empty() => name.to_string_lossy().into_owned(),
            _ => rel.to_string_lossy().into_owned(),
        }
    };

    // TREE_FIDELITY D11 (slice 5): a link is an entry of each walk, as a
    // transfer's scan has it — never followed, never entered — compared by
    // what it holds. (A Windows source carries none yet; there, as before.)
    let enumerator = FileEnumerator::new(filter).carrying_links(cfg!(unix));

    // check-unread-dir-silent: each walk as a transfer's scan walks, and
    // what it could not read kept — it was dropped, and `check` vouched for
    // a directory it had never read. TREE_FIDELITY D11: and each directory
    // that walk carries, by the one rule a transfer's scan follows.
    // LIST_JOBS: under a list, each side is its entries alone; what the
    // source no longer holds as it was is the source's error.
    let mut src_skipped: Vec<(String, String)> = Vec::new();
    let (src_entries, src_outcome, src_directories) = match selection {
        None => enumerator.enumerate_carrying(src_root),
        // The source held as typed, as the list's resolution held it.
        Some(entries) => enumerator.enumerate_selection_carrying(
            src_root,
            crate::rooted::RootLink::as_typed(src_root),
            entries,
            &mut |entry, why| {
                src_skipped.push((
                    entry.shown(),
                    format!("source: listed entry {}: {}", entry.number, why.said()),
                ))
            },
        ),
    }
    .with_context(|| format!("enumerate source {}", src_root.display()))?;
    // A listed link is looked for at the destination as itself.
    let looked_at = source_name.as_ref().map(|_| {
        if listed_link {
            std::fs::symlink_metadata(dst_root)
        } else {
            std::fs::metadata(dst_root)
        }
    });
    let (dst_entries, dst_outcome, dst_directories) = match looked_at {
        // check-file-dir-empty-name: nothing of the file's name where it
        // is looked for — the file is missing on the destination.
        Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            (Vec::new(), EnumerationOutcome::default(), Vec::new())
        }
        // A directory of the file's name: a file where the destination has
        // a directory, as in a tree.
        Some(Ok(found)) if found.is_dir() => (
            vec![EnumeratedEntry {
                absolute_path: dst_root.to_path_buf(),
                relative_path: PathBuf::new(),
                metadata: crate::enumeration::EntryMetadata::from(&found),
                kind: EntryKind::Directory,
            }],
            EnumerationOutcome::default(),
            Vec::new(),
        ),
        _ => {
            let enumerator = enumerator.answering_to(source_name.clone());
            match selection {
                None => enumerator.enumerate_carrying(dst_root),
                // What the destination lacks of an entry is missing there.
                // Its root is followed as a destination always is — except
                // where it is the source's one entry, under its name: that
                // is looked at itself.
                Some(entries) => enumerator.enumerate_selection_carrying(
                    dst_root,
                    if source_name.is_some() {
                        crate::rooted::RootLink::Itself
                    } else {
                        crate::rooted::RootLink::Followed
                    },
                    entries,
                    &mut |_, _| {},
                ),
            }
            .with_context(|| format!("enumerate destination {}", dst_root.display()))?
        }
    };
    let unread_on = |outcome: &EnumerationOutcome, side| -> Vec<Unread> {
        outcome
            .suppressed_errors
            .iter()
            .map(|error| Unread::of(error, side))
            .collect()
    };
    let src_unread = unread_on(&src_outcome, Side::Source);
    let dst_unread = unread_on(&dst_outcome, Side::Destination);
    // Which destination errors hide a source file: under `one_way` only
    // those are reported — the rest hide only what the destination holds
    // and the source does not, which `one_way` does not ask about.
    let mut dst_unread_hides_source = vec![false; dst_unread.len()];
    let mut compare_errors = Vec::new();

    let src_map: HashMap<PathBuf, &EnumeratedEntry> = src_entries
        .iter()
        .map(|e| (e.relative_path.clone(), e))
        .collect();
    let dst_map: HashMap<PathBuf, &EnumeratedEntry> = dst_entries
        .iter()
        .map(|e| (e.relative_path.clone(), e))
        .collect();

    let mut result = CheckResult::default();

    for src_entry in &src_entries {
        // TREE_FIDELITY D11 (slice 5): a link is compared by the one
        // function that decides what a link made of it must hold
        // ([`crate::link::made_here`]), with what the link at its name at
        // the destination holds — bytes with bytes.
        if let EntryKind::Link { target, points_to } = &src_entry.kind {
            let rel = &src_entry.relative_path;
            let header = crate::link::header(String::new(), None, target.clone(), *points_to);
            let wanted = crate::link::target_of(&header).map(crate::link::must_hold);
            match (dst_map.get(rel).map(|entry| &entry.kind), wanted) {
                (None, _) => {
                    let mut hidden = false;
                    for (unread, hides_source) in
                        dst_unread.iter().zip(dst_unread_hides_source.iter_mut())
                    {
                        if unread.hides(rel) {
                            *hides_source = true;
                            hidden = true;
                        }
                    }
                    if !hidden {
                        result.missing_on_dest.push(shown(rel));
                    }
                }
                (Some(EntryKind::Link { target: held, .. }), Some(Ok(wanted)))
                    if held.as_slice() == wanted =>
                {
                    result.matching += 1
                }
                (Some(EntryKind::Link { .. }), Some(Ok(_))) => result.differing.push(DiffEntry {
                    path: shown(rel),
                    reason: "link target differs".into(),
                    src_size: 0,
                    dst_size: 0,
                }),
                (Some(EntryKind::Link { .. }), Some(Err(failure))) => {
                    result.differing.push(DiffEntry {
                        path: shown(rel),
                        reason: crate::link::reason(failure).into(),
                        src_size: 0,
                        dst_size: 0,
                    })
                }
                (Some(_), _) => result.differing.push(DiffEntry {
                    path: shown(rel),
                    reason: "type mismatch".into(),
                    src_size: 0,
                    dst_size: 0,
                }),
            }
            continue;
        }
        if !matches!(src_entry.kind, EntryKind::File { .. }) {
            continue;
        }
        let rel = &src_entry.relative_path;
        let src_size = match src_entry.kind {
            EntryKind::File { size } => size,
            _ => continue,
        };

        match dst_map.get(rel) {
            None => {
                // check-unread-dir-silent: not seen on the destination
                // because the destination could not be read there — not
                // compared, and not missing. The error says it.
                let mut hidden = false;
                for (unread, hides_source) in
                    dst_unread.iter().zip(dst_unread_hides_source.iter_mut())
                {
                    if unread.hides(rel) {
                        *hides_source = true;
                        hidden = true;
                    }
                }
                if !hidden {
                    result.missing_on_dest.push(shown(rel));
                }
            }
            Some(dst_entry) => {
                let dst_size = match dst_entry.kind {
                    EntryKind::File { size } => size,
                    _ => {
                        result.differing.push(DiffEntry {
                            path: shown(rel),
                            reason: "type mismatch".into(),
                            src_size,
                            dst_size: 0,
                        });
                        continue;
                    }
                };

                if src_size != dst_size {
                    result.differing.push(DiffEntry {
                        path: shown(rel),
                        reason: format!(
                            "size ({} vs {})",
                            format_bytes(src_size),
                            format_bytes(dst_size)
                        ),
                        src_size,
                        dst_size,
                    });
                    continue;
                }

                // TRANSFER_RULINGS T1: the verdict is the one comparison's
                // — `check` agrees with what `copy` would do, a file of the
                // source's size one second apart differing.
                let source = FileFacts::of_entry_at(&src_entry.absolute_path, &src_entry.metadata);
                let target = FileFacts::of_entry_at(&dst_entry.absolute_path, &dst_entry.metadata);
                let (mode, reason) = if use_checksum {
                    (CompareMode::Checksum, "hash mismatch")
                } else {
                    (CompareMode::Default, "mtime differs")
                };
                let hashes = if needs_checksums(source.size, target.size, mode) {
                    compare_hashes(&src_entry.absolute_path, &dst_entry.absolute_path)
                } else {
                    Ok((Vec::new(), Vec::new()))
                };
                let (src_hash, dst_hash) = match hashes {
                    Ok(hashes) => hashes,
                    Err(e) => {
                        compare_errors.push((shown(rel), format!("{e:#}")));
                        continue;
                    }
                };
                // A time that cannot be read is no time: the comparison
                // cannot be made, and is said to be so — never "the same
                // as 1970". cr-r50-4: the one comparison says so, as it
                // does to every transfer.
                match compare_file(
                    &source.with_checksum(&src_hash),
                    &target.with_checksum(&dst_hash),
                    mode,
                ) {
                    Ok(FileStatus::Unchanged) => result.matching += 1,
                    Ok(_) => result.differing.push(DiffEntry {
                        path: shown(rel),
                        reason: reason.into(),
                        src_size,
                        dst_size,
                    }),
                    Err(uncomparable) => {
                        compare_errors.push((shown(rel), uncomparable.reason().to_string()))
                    }
                }
            }
        }
    }

    for dst_entry in &dst_entries {
        // TREE_FIDELITY D11 (slice 5): a link only the destination has is
        // missing on the source, as `mirror` would remove it.
        if matches!(dst_entry.kind, EntryKind::Link { .. }) {
            let rel = &dst_entry.relative_path;
            if !one_way
                && !src_map.contains_key(rel)
                && !src_unread.iter().any(|unread| unread.hides(rel))
            {
                result.missing_on_src.push(shown(rel));
            }
            continue;
        }
        let EntryKind::File { size: dst_size } = dst_entry.kind else {
            continue;
        };
        let rel = &dst_entry.relative_path;
        match src_map.get(rel).map(|src_entry| &src_entry.kind) {
            // check-dir-vs-file-missed: a file where the source has a
            // directory is a difference, as a directory where it has a file
            // is — reported by the path's name, with `one_way` too: the
            // destination holds that path differently. It was passed over,
            // the path being among the source's entries, and two such trees
            // were "no differences found". What the directory holds is
            // missing on the destination file by file, as any source file
            // the destination lacks.
            Some(EntryKind::Directory) => result.differing.push(DiffEntry {
                path: shown(rel),
                reason: "type mismatch".into(),
                src_size: 0,
                dst_size,
            }),
            Some(_) => {}
            // check-unread-dir-silent: nor is a file missing on a source
            // that could not be read where it would be.
            None if !one_way && !src_unread.iter().any(|unread| unread.hides(rel)) => {
                result.missing_on_src.push(shown(rel));
            }
            None => {}
        }
    }

    // TREE_FIDELITY D11 (slice 3): a directory a transfer carries is
    // compared by its presence — one the source carries that the
    // destination has nothing at is missing there (an empty one too); one
    // the destination carries where the source has NOTHING at its path is
    // missing on the source, as `mirror` would remove it. A file on the
    // other side is the type mismatch the file loops report; a directory
    // there, carried or not, is present. Not seen because a side could not
    // be read there: neither compared nor missing.
    for rel in src_directories
        .iter()
        .filter(|rel| !rel.as_os_str().is_empty())
    {
        if dst_map.contains_key(rel) {
            continue;
        }
        let mut hidden = false;
        for (unread, hides_source) in dst_unread.iter().zip(dst_unread_hides_source.iter_mut()) {
            if unread.hides(rel) {
                *hides_source = true;
                hidden = true;
            }
        }
        if !hidden {
            result.missing_on_dest.push(shown(rel));
        }
    }
    if !one_way {
        for rel in dst_directories
            .iter()
            .filter(|rel| !rel.as_os_str().is_empty())
        {
            if !src_map.contains_key(rel) && !src_unread.iter().any(|unread| unread.hides(rel)) {
                result.missing_on_src.push(shown(rel));
            }
        }
    }

    // check-unread-dir-silent: what either walk could not read is an error
    // of that entry, on either side — the source's always, as what it holds
    // there is not known; the destination's unless `one_way` and it hides
    // no source file.
    result.errors = src_unread
        .into_iter()
        .chain(
            dst_unread
                .into_iter()
                .zip(dst_unread_hides_source)
                .filter(|(_, hides_source)| !one_way || *hides_source)
                .map(|(unread, _)| unread),
        )
        .map(|unread| unread.reported)
        .chain(src_skipped)
        .chain(compare_errors)
        .collect();

    Ok(result)
}

/// TREE_FIDELITY D3, D11 (`tf-5m`, ledger F107): a source operand typed as
/// itself that is a link — `check link other` — is that link, as `copy link
/// other` takes it (`tf-5e`): one entry, by the source's name, compared by
/// what it holds (the one function a link made of it must hold by,
/// [`crate::link::must_hold`]) with what stands where `copy` would make it —
/// the destination operand itself where that is a link typed as itself, or
/// no directory, and the entry of the source's name in it where it is a
/// directory — looked at as itself, never followed. A link to nothing is a
/// link too. Typed `link/`, it is what it points to, as before. `check`
/// followed the operand: a dangling one "did not exist", exit 1, and a link
/// to a file checked against that very file was "Missing on source".
#[cfg(unix)]
fn compare_a_link_operand(src: &Path, dst: &Path) -> Result<CheckResult> {
    use std::os::unix::ffi::OsStringExt as _;
    let name = src
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let typed_itself = crate::rooted::RootLink::as_typed(dst) == crate::rooted::RootLink::Itself;
    let dst_is_a_link =
        std::fs::symlink_metadata(dst).is_ok_and(|found| found.file_type().is_symlink());
    let at = if typed_itself && dst_is_a_link {
        dst.to_path_buf()
    } else if std::fs::metadata(dst).is_ok_and(|found| found.is_dir()) {
        dst.join(src.file_name().unwrap_or_default())
    } else {
        dst.to_path_buf()
    };
    let target = std::fs::read_link(src)
        .with_context(|| format!("reading the link {}", src.display()))?
        .into_os_string()
        .into_vec();
    let header = crate::link::header(
        String::new(),
        None,
        target,
        crate::generated::LinkPointsTo::NotKnown,
    );
    let wanted = crate::link::target_of(&header).map(crate::link::must_hold);
    let mut result = CheckResult::default();
    let entry = |reason: &str| DiffEntry {
        path: name.clone(),
        reason: reason.into(),
        src_size: 0,
        dst_size: 0,
    };
    match std::fs::symlink_metadata(&at) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            result.missing_on_dest.push(name.clone())
        }
        Err(error) => result.errors.push((
            name.clone(),
            format!("destination: {}", crate::disk_usage::os_reason(&error)),
        )),
        Ok(found) if found.file_type().is_symlink() => {
            let held = std::fs::read_link(&at)
                .with_context(|| format!("reading the link {}", at.display()))?
                .into_os_string()
                .into_vec();
            match wanted {
                Some(Ok(wanted)) if held.as_slice() == wanted => result.matching += 1,
                Some(Err(failure)) => result.differing.push(entry(crate::link::reason(failure))),
                _ => result.differing.push(entry("link target differs")),
            }
        }
        Ok(_) => result.differing.push(entry("type mismatch")),
    }
    Ok(result)
}

fn compare_hashes(src: &Path, dst: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let s = hash_file(src, ChecksumType::Blake3)
        .with_context(|| format!("hashing {}", src.display()))?;
    let d = hash_file(dst, ChecksumType::Blake3)
        .with_context(|| format!("hashing {}", dst.display()))?;
    Ok((s, d))
}

#[cfg(unix)]
#[cfg(test)]
mod equivalence_tests {
    //! F12 regression tests pinning the documented `blit check`
    //! equivalence model. These don't go through clap; they call
    //! `compare_trees` directly so they're fast and deterministic.
    //! Moved from `blit-cli/src/check.rs` in A.0 alongside the
    //! function they exercise.

    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn write(path: &Path, body: &[u8]) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn matching_files_report_zero_diffs() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write(&src.join("a.txt"), b"hello");
        write(&dst.join("a.txt"), b"hello");
        // Mtime sync so size+mtime equality holds.
        let mtime = std::fs::metadata(src.join("a.txt"))
            .unwrap()
            .modified()
            .unwrap();
        std::fs::set_times(
            dst.join("a.txt"),
            std::fs::FileTimes::new().set_modified(mtime),
        )
        .unwrap();

        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert_eq!(result.matching, 1);
        assert!(result.differing.is_empty());
        assert!(result.missing_on_dest.is_empty());
        assert!(result.missing_on_src.is_empty());
    }

    #[test]
    fn empty_directories_are_part_of_equivalence() {
        // TREE_FIDELITY D11 (slice 3): a transfer carries an empty directory,
        // so `check` compares one by its presence. Source has only an empty
        // directory; destination is empty: it is missing there. It was "zero
        // diffs", the model matching transfers that did not carry one.
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(src.join("empty_dir")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert_eq!(result.matching, 0);
        assert!(result.differing.is_empty(), "{result:#?}");
        assert_eq!(result.missing_on_dest, ["empty_dir"], "{result:#?}");
        assert!(result.missing_on_src.is_empty(), "{result:#?}");
        // The other way round: missing on the source — and not asked under
        // `one_way`.
        let result = compare_trees(&dst, &src, false, false, FileFilter::default()).unwrap();
        assert_eq!(result.missing_on_src, ["empty_dir"], "{result:#?}");
        let result = compare_trees(&dst, &src, false, true, FileFilter::default()).unwrap();
        assert!(result.missing_on_src.is_empty(), "{result:#?}");
        // Both sides holding it: the same.
        std::fs::create_dir_all(dst.join("empty_dir")).unwrap();
        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert!(
            result.differing.is_empty()
                && result.missing_on_dest.is_empty()
                && result.missing_on_src.is_empty(),
            "{result:#?}"
        );
        // A directory the filter leaves nothing of is no directory a copy
        // carries, and is not asked about.
        std::fs::create_dir_all(src.join("only_tmp")).unwrap();
        std::fs::write(src.join("only_tmp/x.tmp"), b"x").unwrap();
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["*.tmp".to_string()];
        let result = compare_trees(&src, &dst, false, false, filter).unwrap();
        assert!(result.missing_on_dest.is_empty(), "{result:#?}");
    }

    /// TREE_FIDELITY D11 (slice 5; before, links were skipped and a tree
    /// differing only in them was identical): a link only the source has is
    /// missing on the destination, one only the destination has is missing
    /// on the source — a link need lead nowhere.
    #[test]
    fn a_link_only_one_side_has_is_missing_on_the_other() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        symlink("nowhere", src.join("link")).unwrap();
        symlink("nowhere", dst.join("theirs")).unwrap();
        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert_eq!(
            result.missing_on_dest,
            vec!["link".to_string()],
            "{result:#?}"
        );
        assert_eq!(
            result.missing_on_src,
            vec!["theirs".to_string()],
            "{result:#?}"
        );
        assert!(result.differing.is_empty(), "{result:#?}");
    }

    /// AC-9 (TREE_FIDELITY D11, slice 5): links are compared by what each
    /// holds, by the function that decides what a made link must hold: the
    /// same target is a match, never followed — a link out of the tree, a
    /// dangling one, one whose target is no text; another target, or a file
    /// where the source has a link, is a difference.
    #[test]
    fn links_are_compared_by_what_each_holds() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        for side in [&src, &dst] {
            std::fs::create_dir_all(side.join("sub")).unwrap();
            symlink("/etc/hostname", side.join("out")).unwrap();
            symlink("nothing/here", side.join("dangling")).unwrap();
            symlink(std::ffi::OsStr::from_bytes(b"t\xff"), side.join("raw")).unwrap();
            symlink("../out", side.join("sub/up")).unwrap();
        }
        let same = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert!(
            same.differing.is_empty() && same.missing_on_dest.is_empty(),
            "the same links are the same trees: {same:#?}"
        );
        assert!(same.missing_on_src.is_empty(), "{same:#?}");
        assert_eq!(same.matching, 4, "{same:#?}");
        std::fs::remove_file(dst.join("dangling")).unwrap();
        symlink("somewhere/else", dst.join("dangling")).unwrap();
        std::fs::remove_file(dst.join("out")).unwrap();
        std::fs::write(dst.join("out"), b"a file").unwrap();
        let differ = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        let mut reasons: Vec<(String, String)> = differ
            .differing
            .iter()
            .map(|entry| (entry.path.clone(), entry.reason.clone()))
            .collect();
        reasons.sort();
        assert_eq!(
            reasons,
            vec![
                ("dangling".to_string(), "link target differs".to_string()),
                ("out".to_string(), "type mismatch".to_string()),
            ],
            "{differ:#?}"
        );
    }

    #[test]
    fn file_vs_directory_at_same_path_diffs_on_file_side() {
        // src has a regular file at "x"; dst has a directory at "x".
        // The diff entry is keyed on the file side (only files
        // populate the equivalence model).
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write(&src.join("x"), b"file");
        std::fs::create_dir_all(dst.join("x")).unwrap();
        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert_eq!(
            result.differing.len(),
            1,
            "expected one diff: {:#?}",
            result
        );
        assert_eq!(result.differing[0].path, "x");
        assert!(result.differing[0].reason.contains("type mismatch"));
    }

    #[test]
    fn missing_on_dest_reported() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write(&src.join("only-here.txt"), b"x");
        std::fs::create_dir_all(&dst).unwrap();
        let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
        assert_eq!(result.missing_on_dest.len(), 1);
        assert_eq!(result.missing_on_dest[0], "only-here.txt");
    }

    #[test]
    fn one_way_ignores_extras_on_dest() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write(&src.join("a.txt"), b"x");
        let mtime = std::fs::metadata(src.join("a.txt"))
            .unwrap()
            .modified()
            .unwrap();
        write(&dst.join("a.txt"), b"x");
        write(&dst.join("extra.txt"), b"y");
        std::fs::set_times(
            dst.join("a.txt"),
            std::fs::FileTimes::new().set_modified(mtime),
        )
        .unwrap();

        let one_way = compare_trees(&src, &dst, false, true, FileFilter::default()).unwrap();
        assert_eq!(one_way.matching, 1);
        // missing_on_src is populated by compare_trees regardless,
        // but the print/exit logic ignores it under one_way.
        assert!(one_way.differing.is_empty());
        assert!(one_way.missing_on_dest.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// TRANSFER_RULINGS T1: `check` says what the one comparison says —
    /// what `copy` would do — for two files of one size at times on both
    /// sides of 1970 and to the fraction: one second apart, either way,
    /// is differing (it allowed two seconds). Asked of `compare_file`
    /// itself, not of a table of its own.
    #[test]
    fn check_gives_the_one_comparisons_answer() {
        let year = 365 * 86_400;
        let pairs: &[((i64, u32), (i64, u32))] = &[
            ((1_700_000_000, 0), (1_700_000_000, 0)),
            ((1_700_000_000, 100_000_000), (1_700_000_000, 800_000_000)),
            ((1_700_000_000, 0), (1_700_000_001, 0)),
            ((1_700_000_001, 0), (1_700_000_000, 0)),
            ((1_700_000_000, 0), (1_700_000_002, 0)),
            ((0, 0), (0, 0)),
            ((-1, 500_000_000), (0, 0)),
            ((-year, 0), (-year, 0)),
            ((-year, 0), (-year - 1, 0)),
        ];
        let mut answers = std::collections::HashSet::new();
        for &((src_s, src_ns), (dst_s, dst_ns)) in pairs {
            let tmp = tempfile::tempdir().unwrap();
            let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
            fs::create_dir_all(&src).unwrap();
            fs::create_dir_all(&dst).unwrap();
            fs::write(src.join("f.txt"), b"same size").unwrap();
            fs::write(dst.join("f.txt"), b"SAME SIZE").unwrap();
            let at = |s, ns| {
                crate::wire_metadata::system_time_of(s)
                    + std::time::Duration::from_nanos(u64::from(ns))
            };
            std::fs::set_times(
                src.join("f.txt"),
                std::fs::FileTimes::new().set_modified(at(src_s, src_ns)),
            )
            .unwrap();
            std::fs::set_times(
                dst.join("f.txt"),
                std::fs::FileTimes::new().set_modified(at(dst_s, dst_ns)),
            )
            .unwrap();
            let copies = compare_file(
                &FileFacts::of_metadata(&fs::metadata(src.join("f.txt")).unwrap()),
                &FileFacts::of_metadata(&fs::metadata(dst.join("f.txt")).unwrap()),
                CompareMode::Default,
            )
            .expect("both times are read")
                != FileStatus::Unchanged;
            answers.insert(copies);
            let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
            assert_eq!(
                (result.matching, result.differing.len(), result.errors.len()),
                if copies { (0, 1, 0) } else { (1, 0, 0) },
                "{:?} against {:?}: {result:?}",
                (src_s, src_ns),
                (dst_s, dst_ns)
            );
        }
        assert_eq!(answers.len(), 2, "the pairs hold both answers");
    }

    /// cr-r50-4: `check` and every transfer give one outcome for a file of
    /// the source's size whose time cannot be read — the one comparison's
    /// [`Uncomparable`](crate::manifest::Uncomparable), here an error of that
    /// entry, on either side. `--checksum` reads no time.
    #[test]
    fn a_time_that_cannot_be_read_is_an_error_of_that_entry() {
        use crate::manifest::Uncomparable;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("f.txt"), b"same bytes").unwrap();
        fs::write(dst.join("f.txt"), b"same bytes").unwrap();
        for (side, kind) in [
            (&dst, Uncomparable::DestinationTimeUnread),
            (&src, Uncomparable::SourceTimeUnread),
        ] {
            let _unread = crate::wire_metadata::time_unreadable_at(side.join("f.txt"));
            let result = compare_trees(&src, &dst, false, false, FileFilter::default()).unwrap();
            assert_eq!(
                (result.matching, result.differing.len()),
                (0, 0),
                "{kind:?}: {result:?}"
            );
            assert_eq!(
                result.errors,
                [("f.txt".to_string(), kind.reason().to_string())],
                "{kind:?}"
            );
            let hashed = compare_trees(&src, &dst, true, false, FileFilter::default()).unwrap();
            assert_eq!(
                (hashed.matching, hashed.errors.len()),
                (1, 0),
                "{kind:?}: {hashed:?}"
            );
        }
    }

    /// check-dir-vs-file-missed: a path that is a directory on one side and
    /// a file on the other is one difference, by its name, whichever side
    /// has which, and with `one_way` too — the destination holds that path
    /// differently. What the directory holds is missing on the other side
    /// file by file, as any file is (on the source's side only without
    /// `one_way`). A destination file where the source had a directory was
    /// passed over: "no differences found".
    #[test]
    fn a_directory_against_a_file_is_a_difference_whichever_side_has_which() {
        let named = |rel: &[&str]| -> String {
            rel.iter()
                .collect::<PathBuf>()
                .to_string_lossy()
                .into_owned()
        };
        // (differing as path and reason, missing on the source, missing on
        // the destination, errors) of the two trees.
        let compared = |src: &Path, dst: &Path, one_way: bool| {
            let result = compare_trees(src, dst, false, one_way, FileFilter::default()).unwrap();
            (
                result
                    .differing
                    .iter()
                    .map(|entry| (entry.path.clone(), entry.reason.clone()))
                    .collect::<Vec<_>>(),
                result.missing_on_src,
                result.missing_on_dest,
                result.errors.len(),
            )
        };
        let mismatch = || vec![(named(&["x"]), "type mismatch".to_string())];
        let none = Vec::<String>::new;
        for holds_more in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (dir_side, file_side) = (tmp.path().join("dirs"), tmp.path().join("files"));
            fs::create_dir_all(dir_side.join("x")).unwrap();
            fs::create_dir_all(&file_side).unwrap();
            fs::write(file_side.join("x"), b"f\n").unwrap();
            if holds_more {
                fs::write(dir_side.join("x").join("a"), b"below").unwrap();
            }
            let below = || {
                if holds_more {
                    vec![named(&["x", "a"])]
                } else {
                    Vec::new()
                }
            };
            for one_way in [false, true] {
                let case = format!("holds more {holds_more}, one way {one_way}");
                // The source has the directory, the destination the file.
                assert_eq!(
                    compared(&dir_side, &file_side, one_way),
                    (mismatch(), none(), below(), 0),
                    "directory to file: {case}"
                );
                // The source has the file, the destination the directory:
                // what it holds is the destination's own, not asked about
                // with `one_way`.
                assert_eq!(
                    compared(&file_side, &dir_side, one_way),
                    (
                        mismatch(),
                        if one_way { none() } else { below() },
                        none(),
                        0
                    ),
                    "file to directory: {case}"
                );
            }
        }
    }

    /// cr-ecm10-4: two single files are one entry, known by the SOURCE's
    /// name. With that name in a list, or in a pattern, a destination of
    /// another name is compared like one of the same name — it used to be
    /// reported missing, being looked for under its own.
    #[test]
    fn a_single_file_is_compared_under_the_sources_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, same, other) = (
            tmp.path().join("Report.txt"),
            tmp.path().join("Saved.bin"),
            tmp.path().join("Other.bin"),
        );
        fs::write(&src, b"the same bytes").unwrap();
        fs::write(&same, b"the same bytes").unwrap();
        fs::write(&other, b"other bytes!!!").unwrap();
        // LIST_JOBS (`check` with a list): a list is resolved into entries
        // and those are compared — the line naming a single-file source by
        // its own name is its root entry, any other names nothing.
        let listed = |source: &Path, line: &str| {
            let resolved = crate::list_jobs::resolve(&crate::list_jobs::ResolveRequest {
                list: format!("{line}\n").as_bytes(),
                list_name: "list.txt",
                source,
                destination_within: None,
            })
            .unwrap();
            crate::list_jobs::Selection::of(&resolved)
                .run_entries()
                .unwrap()
        };
        let compared_listed = |dst: &Path, line: &str| {
            let result = compare_selection(
                &src,
                dst,
                true,
                false,
                FileFilter::default(),
                &listed(&src, line),
            )
            .unwrap();
            (
                result.matching,
                result.differing.len(),
                result.missing_on_dest.len(),
                result.missing_on_src.len(),
            )
        };
        let excluding = |pattern: &str| {
            let mut filter = FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            filter
        };
        let compared = |dst: &Path, filter: FileFilter| {
            let result = compare_trees(&src, dst, true, false, filter).unwrap();
            (
                result.matching,
                result.differing.len(),
                result.missing_on_dest.len(),
                result.missing_on_src.len(),
            )
        };
        // Listed by the source's name: compared, whatever the destination
        // is called.
        assert_eq!(compared_listed(&same, "Report.txt"), (1, 0, 0, 0));
        assert_eq!(compared_listed(&other, "Report.txt"), (0, 1, 0, 0));
        // Listed by the destination's name: the source is not that entry,
        // and nothing is compared — as a copy with that list copies nothing.
        assert_eq!(compared_listed(&same, "Saved.bin"), (0, 0, 0, 0));
        // A pattern naming the source leaves the entry out on both sides;
        // one naming the destination's own name names nothing.
        assert_eq!(compared(&same, excluding("Report.txt")), (0, 0, 0, 0));
        assert_eq!(compared(&other, excluding("*.txt")), (0, 0, 0, 0));
        assert_eq!(compared(&same, excluding("Saved.bin")), (1, 0, 0, 0));
        assert_eq!(compared(&other, excluding("*.bin")), (0, 1, 0, 0));
        // No filter: as before.
        assert_eq!(compared(&same, FileFilter::default()), (1, 0, 0, 0));
        // A source that is a tree is not affected: each entry by its path.
        let (tree_a, tree_b) = (tmp.path().join("a"), tmp.path().join("b"));
        for tree in [&tree_a, &tree_b] {
            fs::create_dir_all(tree).unwrap();
            fs::write(tree.join("Report.txt"), b"x").unwrap();
        }
        let result = compare_selection(
            &tree_a,
            &tree_b,
            true,
            false,
            FileFilter::default(),
            &listed(&tree_a, "Report.txt"),
        )
        .unwrap();
        assert_eq!((result.matching, result.missing_on_dest.len()), (1, 0));
        // And no list of names is read over a walk (LIST_JOBS slice 2).
        let mut names = FileFilter::default();
        names.files_from = Some([PathBuf::from("Report.txt")].into());
        let refused = compare_trees(&tree_a, &tree_b, true, false, names).unwrap_err();
        assert!(
            refused
                .downcast_ref::<crate::transfer_session::ListLinesRefusal>()
                .is_some(),
            "{refused:#}"
        );
    }
}
