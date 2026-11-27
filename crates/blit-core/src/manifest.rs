//! THE comparison of a source file with the destination's file of the same
//! name (TRANSFER_RULINGS T1, D-2026-11-27-4).
//!
//! Every place that asks whether a destination file is up to date asks
//! [`compare_file`]: the session's destination diff on every route (local,
//! push, pull, daemon to daemon — through [`header_transfer_status`]), the
//! local sink's second look before it writes (`copy::compare`), the core's
//! public `MirrorPlanner`, and `blit check`. Each gathers the two files'
//! [`FileFacts`] its own way; none decides on its own.

use crate::generated::{ComparisonMode, FileHeader};

/// How to compare files between source and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareMode {
    /// Default: up to date when the size and the time — whole seconds,
    /// compared exactly — are the source's; otherwise copied, a
    /// destination that is older or newer alike.
    #[default]
    Default,
    /// Compare only by size, ignore modification time.
    SizeOnly,
    /// Transfer all files unconditionally.
    IgnoreTimes,
    /// Transfer every file, whatever the target holds.
    Force,
    /// Checksum mode: Transfer if checksums differ (slower but more accurate).
    /// For remote transfers, server computes checksums on demand.
    Checksum,
}

/// Canonical mapping from the wire enum. `Unspecified` folds to the
/// historical default, matching `NormalizedTransferOperation` and the
/// diff planner's defensive handling.
impl From<ComparisonMode> for CompareMode {
    fn from(mode: ComparisonMode) -> Self {
        match mode {
            ComparisonMode::Checksum => CompareMode::Checksum,
            ComparisonMode::SizeOnly => CompareMode::SizeOnly,
            ComparisonMode::IgnoreTimes => CompareMode::IgnoreTimes,
            ComparisonMode::Force => CompareMode::Force,
            ComparisonMode::Unspecified | ComparisonMode::SizeMtime => CompareMode::Default,
        }
    }
}

/// Status of a file after manifest comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// The destination's file is up to date by the mode in force — under
    /// the default, its size and its time are the source's.
    Unchanged,
    /// The destination's file is to be written over by the source's.
    Modified,
    /// File exists on source but not on target.
    New,
    /// File exists on target and should be skipped (ignore_existing mode).
    SkippedExisting,
}

/// Options for the per-entry manifest comparison.
/// (`include_deletions` and the materialized `compare_manifests`
/// aggregate died at otp-11b with their last caller — session
/// deletions are the otp-6b mirror pass, a whole-tree diff at
/// SourceDone, never a per-entry flag.)
#[derive(Debug, Clone, Default)]
pub struct CompareOptions {
    /// How to compare files.
    pub mode: CompareMode,
    /// If true, skip files that already exist on target (regardless of differences).
    pub ignore_existing: bool,
}

/// What [`compare_file`] knows of one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFacts<'a> {
    /// Its length in bytes.
    pub size: u64,
    /// Its time, as the one conversion gives it
    /// ([`crate::wire_metadata::unix_seconds`]: signed whole seconds, the
    /// second the time falls in); `None` when it could not be read.
    pub mtime_seconds: Option<i64>,
    /// Its Blake3 hash where one was computed; empty otherwise.
    pub checksum: &'a [u8],
}

impl<'a> FileFacts<'a> {
    /// The facts a manifest header carries. A header's time was read, or
    /// the entry would not be on the manifest (an unreadable time is that
    /// entry's failure at the scan).
    pub fn of_header(header: &'a FileHeader) -> Self {
        Self {
            size: header.size,
            mtime_seconds: Some(header.mtime_seconds),
            checksum: &header.checksum,
        }
    }

    /// The facts a look at a file gives — its length and its time — with
    /// no hash.
    pub fn of_metadata(metadata: &std::fs::Metadata) -> FileFacts<'static> {
        FileFacts {
            size: metadata.len(),
            mtime_seconds: crate::wire_metadata::mtime_seconds(metadata),
            checksum: &[],
        }
    }

    /// The same facts, with `checksum` as the file's hash.
    pub fn with_checksum(self, checksum: &[u8]) -> FileFacts<'_> {
        FileFacts {
            size: self.size,
            mtime_seconds: self.mtime_seconds,
            checksum,
        }
    }
}

/// Whether [`compare_file`] would read a hash of these two files under
/// `mode` — so a caller hashes them only then: `--checksum`, and files of
/// one size (a size that differs is already a difference).
pub fn needs_checksums(source_size: u64, target_size: u64, mode: CompareMode) -> bool {
    mode == CompareMode::Checksum && source_size == target_size
}

/// Status of one source header against the target's view of the same
/// path — its [`FileFacts`] when the target has the path, `None` when it
/// doesn't. The unified `transfer_session` destination diff (which stats
/// its own filesystem per entry instead of materializing a full target
/// manifest) calls it for every manifest entry, on every route; the
/// verdict itself is [`compare_file`]'s.
pub fn header_transfer_status(
    src: &FileHeader,
    target: Option<FileFacts<'_>>,
    options: &CompareOptions,
) -> FileStatus {
    match target {
        None => FileStatus::New,
        // `--ignore-existing`: whatever stands there is kept, whatever
        // its size or time.
        Some(_) if options.ignore_existing => FileStatus::SkippedExisting,
        Some(target) => compare_file(&FileFacts::of_header(src), &target, options.mode),
    }
}

/// THE comparison: is the destination's file of `target`'s facts up to date
/// with the source's of `source`'s, under `mode`? (TRANSFER_RULINGS T1,
/// D-2026-11-27-4: the source is the truth.) `ignore_existing` is the
/// caller's, before it asks.
///
/// - Default: [`FileStatus::Unchanged`] exactly when the two sizes are
///   equal AND the two times are known and the same whole second — compared
///   exactly, with no allowance for a filesystem that keeps coarser times
///   (FAT keeps even seconds: its rounded files are copied again on each
///   run, and `--size-only` is the option for such a destination). Every
///   other pair is [`FileStatus::Modified`]: a destination that is OLDER or
///   NEWER alike, one second apart either way, and a time that could not
///   be read on either side.
/// - `SizeOnly`: Unchanged when the sizes are equal; times are not read.
/// - `Checksum`: Unchanged when the sizes are equal and both hashes are
///   present and equal; a missing hash transfers. Times are not read.
/// - `IgnoreTimes`, `Force`: always Modified.
///
/// Never [`FileStatus::New`] or [`FileStatus::SkippedExisting`]: those are
/// about whether a target exists, which the caller knows.
pub fn compare_file(
    source: &FileFacts<'_>,
    target: &FileFacts<'_>,
    mode: CompareMode,
) -> FileStatus {
    let same = match mode {
        // R58-F9: Force means "transfer regardless of target state" per
        // the proto contract — the comparison never second-guesses it.
        CompareMode::IgnoreTimes | CompareMode::Force => false,
        CompareMode::SizeOnly => source.size == target.size,
        CompareMode::Default => {
            source.size == target.size
                && source.mtime_seconds.is_some()
                && source.mtime_seconds == target.mtime_seconds
        }
        // Checksums not available (a daemon run without server checksums)
        // cannot show the bytes are the same: transferred.
        CompareMode::Checksum => {
            source.size == target.size
                && !source.checksum.is_empty()
                && source.checksum == target.checksum
        }
    };
    if same {
        FileStatus::Unchanged
    } else {
        FileStatus::Modified
    }
}

#[cfg(test)]
mod tests {
    //! Direct pins on `header_transfer_status` — the live per-entry
    //! compare owner every session diff routes through. Converted 1:1
    //! from the retired `compare_manifests` test block at otp-11b
    //! (the three aggregate-shape tests — empty manifests, deletion
    //! tracking, the mixed scenario — retired with the aggregate;
    //! deletions are pinned on the session mirror pass).

    use super::*;

    fn header(path: &str, size: u64, mtime: i64) -> FileHeader {
        header_with_checksum(path, size, mtime, vec![])
    }

    fn header_with_checksum(path: &str, size: u64, mtime: i64, checksum: Vec<u8>) -> FileHeader {
        FileHeader {
            relative_path: path.to_string(),
            size,
            mtime_seconds: mtime,
            permissions: 0o644,
            checksum,
            windows_metadata: None,
            raw_relative_path: None,
        }
    }

    fn status(src: &FileHeader, target: Option<&FileHeader>, opts: &CompareOptions) -> FileStatus {
        header_transfer_status(src, target.map(FileFacts::of_header), opts)
    }

    fn mode_opts(mode: CompareMode) -> CompareOptions {
        CompareOptions {
            mode,
            ..Default::default()
        }
    }

    #[test]
    fn absent_target_is_new() {
        let src = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, None, &CompareOptions::default()),
            FileStatus::New
        );
    }

    #[test]
    fn matching_size_and_mtime_is_unchanged() {
        let src = header("a.txt", 100, 1000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &CompareOptions::default()),
            FileStatus::Unchanged
        );
    }

    #[test]
    fn size_difference_is_modified() {
        let src = header("a.txt", 200, 1000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &CompareOptions::default()),
            FileStatus::Modified
        );
    }

    #[test]
    fn newer_source_mtime_is_modified() {
        let src = header("a.txt", 100, 2000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &CompareOptions::default()),
            FileStatus::Modified
        );
    }

    /// TRANSFER_RULINGS T1 (D-2026-11-27-4, superseding otp-4a's "skip if
    /// the target is newer"): same size, NEWER destination — copied, the
    /// source is the truth.
    #[test]
    fn a_newer_target_of_the_same_size_is_copied() {
        let src = header("a.txt", 100, 1000);
        let dst = header("a.txt", 100, 2000);
        assert_eq!(
            status(&src, Some(&dst), &CompareOptions::default()),
            FileStatus::Modified
        );
    }

    /// TRANSFER_RULINGS T1 — THE rule, as a rule, in the one place it is
    /// tested as one: under the default a destination file is up to date
    /// exactly when its size and its time, in whole seconds compared
    /// exactly, are the source's. Older or newer, one second either way,
    /// at 1970, before it, or unread: copied. Every other place that
    /// compares is held to giving `compare_file`'s answer, not this table.
    #[test]
    fn the_default_is_up_to_date_only_at_the_same_size_and_second() {
        let facts = |size: u64, seconds: Option<i64>| FileFacts {
            size,
            mtime_seconds: seconds,
            checksum: &[],
        };
        let year = 365 * 86_400;
        // (source, destination, up to date)
        let pairs: &[((u64, Option<i64>), (u64, Option<i64>), bool)] = &[
            ((5, Some(1_700_000_000)), (5, Some(1_700_000_000)), true),
            ((5, Some(1_700_000_000)), (5, Some(1_700_000_001)), false),
            ((5, Some(1_700_000_001)), (5, Some(1_700_000_000)), false),
            ((5, Some(1_700_000_000)), (5, Some(1_700_003_600)), false),
            ((5, Some(1_700_003_600)), (5, Some(1_700_000_000)), false),
            // FAT keeps even seconds: 21 read back as 20 is not 21.
            ((5, Some(21)), (5, Some(20)), false),
            ((5, Some(21)), (5, Some(22)), false),
            ((5, Some(1_700_000_000)), (6, Some(1_700_000_000)), false),
            ((6, Some(1_700_000_000)), (5, Some(1_700_000_000)), false),
            // 1970 itself, the second before it, a year before it.
            ((5, Some(0)), (5, Some(0)), true),
            ((5, Some(-1)), (5, Some(-1)), true),
            ((5, Some(-year)), (5, Some(-year)), true),
            ((5, Some(0)), (5, Some(-1)), false),
            ((5, Some(-1)), (5, Some(0)), false),
            ((5, Some(-year)), (5, Some(-year + 1)), false),
            ((5, Some(-year)), (5, Some(-year - 1)), false),
            // A time that could not be read is no time — never 1970.
            ((5, Some(0)), (5, None), false),
            ((5, None), (5, Some(0)), false),
            ((5, None), (5, None), false),
            ((0, Some(7)), (0, Some(7)), true),
            ((0, Some(7)), (0, Some(8)), false),
        ];
        for &((src_size, src_time), (dst_size, dst_time), up_to_date) in pairs {
            let verdict = compare_file(
                &facts(src_size, src_time),
                &facts(dst_size, dst_time),
                CompareMode::Default,
            );
            assert_eq!(
                verdict,
                if up_to_date {
                    FileStatus::Unchanged
                } else {
                    FileStatus::Modified
                },
                "source ({src_size}, {src_time:?}) against destination ({dst_size}, {dst_time:?})"
            );
        }
    }

    /// The other modes are what they were: `--size-only` reads no time,
    /// `--checksum` reads the hashes, `--ignore-times` and `--force` copy.
    #[test]
    fn the_other_modes_read_no_time() {
        let a = FileFacts {
            size: 5,
            mtime_seconds: Some(1_000),
            checksum: &[1, 2],
        };
        let newer = FileFacts {
            mtime_seconds: Some(2_000),
            ..a
        };
        let unread = FileFacts {
            mtime_seconds: None,
            ..a
        };
        for target in [newer, unread] {
            assert_eq!(
                compare_file(&a, &target, CompareMode::SizeOnly),
                FileStatus::Unchanged
            );
            assert_eq!(
                compare_file(&a, &target, CompareMode::Checksum),
                FileStatus::Unchanged
            );
            assert_eq!(
                compare_file(&a, &target, CompareMode::IgnoreTimes),
                FileStatus::Modified
            );
            assert_eq!(
                compare_file(&a, &target, CompareMode::Force),
                FileStatus::Modified
            );
        }
        assert_eq!(
            compare_file(&a, &a, CompareMode::IgnoreTimes),
            FileStatus::Modified
        );
        assert!(needs_checksums(5, 5, CompareMode::Checksum));
        assert!(!needs_checksums(5, 6, CompareMode::Checksum));
        assert!(!needs_checksums(5, 5, CompareMode::Default));
    }

    /// R58-F9: Force means "transfer regardless of target state" — the
    /// compare layer must not second-guess, even a newer target.
    #[test]
    fn force_overwrites_newer_target() {
        let src = header("a.txt", 100, 1000);
        let dst = header("a.txt", 100, 2000);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::Force)),
            FileStatus::Modified
        );
    }

    #[test]
    fn size_only_ignores_mtime_difference() {
        let src = header("a.txt", 100, 2000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::SizeOnly)),
            FileStatus::Unchanged
        );
    }

    #[test]
    fn ignore_times_transfers_identical_file() {
        let src = header("a.txt", 100, 1000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::IgnoreTimes)),
            FileStatus::Modified
        );
    }

    /// `--ignore-existing`: any existing target skips regardless of
    /// differences; absent targets still transfer.
    #[test]
    fn ignore_existing_skips_existing_but_not_new() {
        let opts = CompareOptions {
            ignore_existing: true,
            ..Default::default()
        };
        let modified_src = header("exists.txt", 200, 2000);
        let dst = header("exists.txt", 100, 1000);
        assert_eq!(
            status(&modified_src, Some(&dst), &opts),
            FileStatus::SkippedExisting
        );
        let new_src = header("new.txt", 100, 1000);
        assert_eq!(status(&new_src, None, &opts), FileStatus::New);
    }

    /// Checksum mode: content-equal skips even with a different mtime
    /// (the cell `--checksum` exists for).
    #[test]
    fn checksum_same_checksum_skips_despite_mtime() {
        let sum = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let src = header_with_checksum("a.txt", 100, 1000, sum.clone());
        let dst = header_with_checksum("a.txt", 100, 2000, sum);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::Checksum)),
            FileStatus::Unchanged
        );
    }

    #[test]
    fn checksum_different_checksum_transfers() {
        let src = header_with_checksum("a.txt", 100, 1000, vec![1, 2, 3, 4]);
        let dst = header_with_checksum("a.txt", 100, 1000, vec![5, 6, 7, 8]);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::Checksum)),
            FileStatus::Modified
        );
    }

    /// Missing checksums under Checksum mode transfer conservatively
    /// (server checksums disabled ⇒ content cannot be verified).
    #[test]
    fn checksum_missing_checksums_transfer_conservatively() {
        let src = header("a.txt", 100, 1000);
        let dst = header("a.txt", 100, 1000);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::Checksum)),
            FileStatus::Modified
        );
    }

    /// `ignore_existing` wins BEFORE the mode is consulted — even
    /// Checksum-mode candidates skip when the target exists.
    #[test]
    fn ignore_existing_wins_over_checksum_mode() {
        let opts = CompareOptions {
            mode: CompareMode::Checksum,
            ignore_existing: true,
        };
        let src = header_with_checksum("a.txt", 100, 1000, vec![1, 2]);
        let dst = header_with_checksum("a.txt", 100, 1000, vec![3, 4]);
        assert_eq!(status(&src, Some(&dst), &opts), FileStatus::SkippedExisting);
    }

    /// Every mode reports an absent target as New (the mode only
    /// applies once a target exists).
    #[test]
    fn absent_target_is_new_in_every_mode() {
        for mode in [
            CompareMode::Default,
            CompareMode::SizeOnly,
            CompareMode::IgnoreTimes,
            CompareMode::Force,
            CompareMode::Checksum,
        ] {
            let src = header("a.txt", 100, 1000);
            assert_eq!(
                status(&src, None, &mode_opts(mode)),
                FileStatus::New,
                "mode {mode:?}"
            );
        }
    }

    #[test]
    fn checksum_size_difference_transfers_without_hashing() {
        let sum = vec![1, 2, 3, 4];
        let src = header_with_checksum("a.txt", 200, 1000, sum.clone());
        let dst = header_with_checksum("a.txt", 100, 1000, sum);
        assert_eq!(
            status(&src, Some(&dst), &mode_opts(CompareMode::Checksum)),
            FileStatus::Modified
        );
    }
}
