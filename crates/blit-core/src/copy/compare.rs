//! The local sink's second look at a destination before it writes, and the
//! by-path comparisons the core's public planners use. None of them
//! decides: each gathers the two files' facts and asks the one comparison,
//! [`crate::manifest::compare_file`] (TRANSFER_RULINGS T1).

use crate::checksum::{self, ChecksumType};
use crate::generated::ComparisonMode;
use crate::manifest::{compare_file, needs_checksums, CompareMode, FileFacts, FileStatus};
use eyre::{Context, Result};
use std::path::Path;

/// What stands at `dst`, when it is something a copy can be THE SAME AS:
/// a regular file (or a link to one). `None` when nothing is there — and
/// when what is there is no file (cr-ecm12-3). A directory has a size and
/// a time too: where the two happened to pass the test — Btrfs gives a
/// directory holding one entry a size of twenty bytes or so — a directory
/// standing in a file's place was taken for the file already copied, and
/// the run reported one file copied, no bytes, exit 0. Such an entry
/// needs copying, and the write says why it cannot be.
fn comparable(dst: &Path) -> Option<std::fs::Metadata> {
    std::fs::metadata(dst)
        .ok()
        .filter(std::fs::Metadata::is_file)
}

/// Whether the source of `src_meta` is to be written over what stands at
/// `dst` under `mode`: the one comparison's answer
/// ([`compare_file`]), the facts gathered here. Nothing comparable at
/// `dst` (nothing, or no file) is copied to. `hash_source` gives the
/// source's hash, asked for only when the comparison reads one.
/// cr-r50-4: a pair the comparison cannot compare (a time it needs could
/// not be read) is an error — the [`crate::manifest::Uncomparable`] kind
/// itself, for a caller to find by its type — and is not copied.
/// cr-r50-7: both hashes are by `algorithm`, which `hash_source` hashes by
/// too.
fn needs_copy(
    src_meta: &std::fs::Metadata,
    hash_source: impl FnOnce() -> Result<Vec<u8>>,
    dst: &Path,
    mode: CompareMode,
    algorithm: ChecksumType,
) -> Result<bool> {
    let Some(dst_meta) = comparable(dst) else {
        return Ok(true);
    };
    let source = FileFacts::of_metadata(src_meta);
    let target = FileFacts::of_file(dst, &dst_meta);
    let (src_hash, dst_hash) = if needs_checksums(source.size, target.size, mode) {
        (
            hash_source()?,
            checksum::hash_file(dst, algorithm)
                .with_context(|| format!("hashing dest {}", dst.display()))?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let status = compare_file(
        &source.with_checksum(&src_hash),
        &target.with_checksum(&dst_hash),
        mode,
    )
    .map_err(eyre::Report::new)?;
    Ok(status != FileStatus::Unchanged)
}

/// Check if a file needs to be copied (for mirror mode): by its hash with
/// `use_checksum`, by the default comparison otherwise.
pub fn file_needs_copy(src: &Path, dst: &Path, use_checksum: bool) -> Result<bool> {
    file_needs_copy_with_mode(
        src,
        dst,
        if use_checksum {
            ComparisonMode::Checksum
        } else {
            ComparisonMode::SizeMtime
        },
    )
}

/// Like file_needs_copy, but with explicit checksum selection: a file of
/// the source's size is compared by its hash in the algorithm named —
/// copied when the two differ, whatever their times — and with `None` by
/// the default comparison.
///
/// cr-r50-7: hashed by the algorithm named. Only Blake3 was a hash
/// comparison here; `XxHash3` and `Md5` fell to the default, size and
/// second, so two files of one size and second and other bytes were "no
/// copy" under each.
pub fn file_needs_copy_with_checksum_type(
    src: &Path,
    dst: &Path,
    checksum: Option<ChecksumType>,
) -> Result<bool> {
    let Some(algorithm) = checksum else {
        return file_needs_copy(src, dst, false);
    };
    let src_meta = src
        .metadata()
        .with_context(|| format!("stat source {} to compare", src.display()))?;
    needs_copy(
        &src_meta,
        || {
            checksum::hash_file(src, algorithm)
                .with_context(|| format!("hashing source {}", src.display()))
        },
        dst,
        CompareMode::Checksum,
        algorithm,
    )
}

/// Per-mode comparison predicate. Returns `true` when the source file
/// should be transferred to the destination given the comparison mode.
///
/// Centralized so single-file copy, the streaming sink, and the diff
/// planner share one decision tree — R58 review-followup found three
/// sites that disagreed (single-file copy + sink both ignored
/// `compare_mode` entirely and second-guessed the planner with the
/// old SizeMtime-only helper, defeating `--force` / `--ignore-times`
/// / `--size-only`). TRANSFER_RULINGS T1: the tree itself is
/// [`compare_file`]'s — under the default, a file of the source's size
/// and second is up to date, any other is copied (a destination that is
/// newer too).
///
/// `ignore_existing` is orthogonal and must be handled by the caller
/// before invoking this function.
pub fn file_needs_copy_with_mode(src: &Path, dst: &Path, mode: ComparisonMode) -> Result<bool> {
    let src_meta = src
        .metadata()
        .with_context(|| format!("stat source {} to compare", src.display()))?;
    needs_copy(
        &src_meta,
        || {
            checksum::hash_file(src, ChecksumType::Blake3)
                .with_context(|| format!("hashing source {}", src.display()))
        },
        dst,
        mode.into(),
        ChecksumType::Blake3,
    )
}

/// [`file_needs_copy_with_mode`] on an already-OPENED source handle
/// (ssc-4, SOURCE_SIDE_CONTAINMENT D-C): every source fact — size, mtime,
/// hash — comes from `src` and `src_meta` (the handle's own metadata),
/// never from a path re-stat that could describe a replacement inode.
/// Leaves the handle rewound to offset 0.
pub fn file_needs_copy_with_mode_opened(
    src: &mut std::fs::File,
    src_meta: &std::fs::Metadata,
    dst: &Path,
    mode: ComparisonMode,
) -> Result<bool> {
    use std::io::{Seek, SeekFrom};
    needs_copy(
        src_meta,
        || {
            src.seek(SeekFrom::Start(0))?;
            let hash = checksum::hash_reader(&mut *src, ChecksumType::Blake3)
                .context("hashing the opened source")?;
            src.seek(SeekFrom::Start(0))?;
            Ok(hash)
        },
        dst,
        mode.into(),
        ChecksumType::Blake3,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cr-ecm12-3: a directory standing where a file is to go is never
    /// "the file, already copied" — whatever size and time the filesystem
    /// gives it. The source here is made to have exactly the directory's
    /// size and its time, so the comparison has nothing else to go by.
    #[test]
    fn a_directory_is_never_the_same_as_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Report.txt");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("inside"), b"x").unwrap();
        let there = std::fs::metadata(&dir).unwrap();
        let src = tmp.path().join("source");
        std::fs::write(&src, vec![b'x'; there.len() as usize]).unwrap();
        std::fs::set_times(
            &src,
            std::fs::FileTimes::new().set_modified(there.modified().unwrap()),
        )
        .unwrap();
        let here = std::fs::metadata(&src).unwrap();
        assert_eq!(here.len(), there.len(), "the same size");
        assert_eq!(
            here.modified().unwrap(),
            there.modified().unwrap(),
            "the same time"
        );

        for mode in [
            ComparisonMode::SizeMtime,
            ComparisonMode::Unspecified,
            ComparisonMode::SizeOnly,
            ComparisonMode::Checksum,
        ] {
            assert!(
                file_needs_copy_with_mode(&src, &dir, mode).unwrap(),
                "{mode:?}: by path"
            );
            let mut opened = std::fs::File::open(&src).unwrap();
            assert!(
                file_needs_copy_with_mode_opened(&mut opened, &here, &dir, mode).unwrap(),
                "{mode:?}: by the opened source"
            );
        }
        assert!(file_needs_copy(&src, &dir, false).unwrap());
        assert!(file_needs_copy(&src, &dir, true).unwrap());

        // A regular file of that size and time is the same, as ever.
        let copy = tmp.path().join("copy");
        std::fs::copy(&src, &copy).unwrap();
        std::fs::set_times(
            &copy,
            std::fs::FileTimes::new().set_modified(there.modified().unwrap()),
        )
        .unwrap();
        assert!(!file_needs_copy_with_mode(&src, &copy, ComparisonMode::SizeMtime).unwrap());
        assert!(!file_needs_copy(&src, &copy, true).unwrap());
        // And nothing there needs copying.
        assert!(file_needs_copy(&src, &tmp.path().join("missing"), false).unwrap());
    }

    /// cr-r50-7: the public helper hashes by the algorithm its caller
    /// names. Two files of one size and one second with other bytes are a
    /// copy under each algorithm the type offers — `XxHash3` and `Md5` said
    /// "no copy" — and two of the same bytes are not; with none named the
    /// default comparison reads no bytes, as it does everywhere.
    #[test]
    fn the_helper_hashes_by_the_algorithm_named() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, other, same) = (
            tmp.path().join("source"),
            tmp.path().join("other bytes"),
            tmp.path().join("same bytes"),
        );
        std::fs::write(&src, b"the source's bytes").unwrap();
        std::fs::write(&other, b"THE SOURCE'S BYTES").unwrap();
        std::fs::write(&same, b"the source's bytes").unwrap();
        let second = crate::wire_metadata::system_time_of(1_700_000_000);
        for path in [&src, &other, &same] {
            std::fs::set_times(path, std::fs::FileTimes::new().set_modified(second)).unwrap();
        }
        assert_eq!(
            std::fs::metadata(&src).unwrap().len(),
            std::fs::metadata(&other).unwrap().len(),
            "one size"
        );
        for algorithm in [
            ChecksumType::Blake3,
            ChecksumType::XxHash3,
            ChecksumType::Md5,
        ] {
            assert!(
                file_needs_copy_with_checksum_type(&src, &other, Some(algorithm)).unwrap(),
                "{algorithm:?}: other bytes are a copy"
            );
            assert!(
                !file_needs_copy_with_checksum_type(&src, &same, Some(algorithm)).unwrap(),
                "{algorithm:?}: the same bytes are not"
            );
        }
        assert!(!file_needs_copy_with_checksum_type(&src, &other, None).unwrap());
    }

    /// cr-r50-4: the local sink's second look gives the one comparison's
    /// answer for a destination of the source's size whose time cannot be
    /// read: it cannot be compared — an error of the kind itself, which the
    /// sink makes that file's failure, nothing written — where it said
    /// "copy". The modes that read no time answer as ever.
    #[test]
    fn a_destination_whose_time_cannot_be_read_is_not_compared() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src, dst) = (root.join("source"), root.join("destination"));
        std::fs::write(&src, b"source").unwrap();
        std::fs::write(&dst, b"theirs").unwrap();
        let src_meta = std::fs::metadata(&src).unwrap();
        let _unread = crate::wire_metadata::time_unreadable_at(dst.clone());
        let by_path = file_needs_copy_with_mode(&src, &dst, ComparisonMode::SizeMtime)
            .expect_err("not compared");
        let mut opened = std::fs::File::open(&src).unwrap();
        let by_handle = file_needs_copy_with_mode_opened(
            &mut opened,
            &src_meta,
            &dst,
            ComparisonMode::SizeMtime,
        )
        .expect_err("not compared");
        for error in [by_path, by_handle] {
            assert_eq!(
                error.downcast_ref::<crate::manifest::Uncomparable>(),
                Some(&crate::manifest::Uncomparable::DestinationTimeUnread)
            );
        }
        assert!(!file_needs_copy_with_mode(&src, &dst, ComparisonMode::SizeOnly).unwrap());
        for mode in [
            ComparisonMode::Checksum,
            ComparisonMode::IgnoreTimes,
            ComparisonMode::Force,
        ] {
            assert!(
                file_needs_copy_with_mode(&src, &dst, mode).unwrap(),
                "{mode:?}"
            );
        }
    }
}
