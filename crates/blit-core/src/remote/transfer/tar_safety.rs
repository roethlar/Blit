//! Shared safe tar-shard extraction primitive.
//!
//! One production site consumes tar shards since the otp-10/11 driver
//! deletions unified every route on the session sink:
//!
//!   - `crates/blit-core/src/remote/transfer/sink.rs::write_tar_shard_payload`
//!     (both carriers, every topology, local included)
//!
//! (The pre-unification consumers this doc once named —
//! `remote/pull.rs`, `service/push/data_plane.rs` — were deleted with
//! their drivers; `write_extracted_file`/`write_extracted_shard` below
//! remain as the sequential convenience wrappers, currently with no
//! production caller.)
//!
//! Every consumer needs the same safety policy:
//!
//!   1. Reject non-regular entries (no symlinks, hardlinks, or device
//!      nodes — a hostile tar can otherwise materialize a symlink at
//!      a benign path that escapes the destination root on later
//!      writes; this is the R5-F2 class of bug).
//!   2. Verify each entry corresponds to an expected `FileHeader` and
//!      that the tar header's declared size matches the manifest's
//!      declared size and is within the local cap, *before*
//!      allocating (R6-F1).
//!   3. Validate the path through `path_safety::validate_wire_path`
//!      and `safe_join`.
//!   4. Allocate via `try_reserve_exact` and read bytes manually
//!      (never `Entry::unpack`).
//!   5. Surface mtime and Unix permissions from the `FileHeader` so
//!      callers can apply them and avoid size+mtime resync churn
//!      (R6-F3).
//!
//! Each caller has different surrounding concerns (eyre vs `Status`
//! errors, parallel vs sequential writes, buffer-pool reuse) so the
//! helper returns a `Vec<ExtractedFile>` and lets the caller adapt.
//! `write_extracted_file` is provided as a convenience for the
//! sequential-write case, and `write_extracted_shard` wraps it in the
//! per-member containment fold the parallel sink writers use.

use std::collections::HashMap;
use std::fs::FileTimes;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use eyre::{bail, eyre, Context, Result};
use tar::{Archive, EntryType};

use super::sink::SinkOutcome;
use crate::generated::{FileHeader, WindowsFileMetadata};
use crate::path_safety;

/// Default per-entry / per-shard byte cap. Tar shards target 4–64 MiB;
/// 256 MiB is comfortable headroom while bounding pathological
/// allocations from a hostile or buggy peer.
pub const MAX_TAR_SHARD_BYTES: u64 = 256 * 1024 * 1024;

/// Tunable knobs for `safe_extract_tar_shard`.
#[derive(Debug, Clone)]
pub struct TarShardExtractOptions {
    /// Reject any entry whose `FileHeader.size` exceeds this cap.
    /// Also bounds the per-entry allocation.
    pub max_entry_bytes: u64,
    /// When true (default), every header in `expected_headers` must
    /// be matched by an entry in the tar — leftover headers produce
    /// `Err`. Required for the strict "manifest is the wire contract"
    /// receivers (push receive, pull gRPC fallback). Set to false
    /// only when the caller knows extra headers may legitimately be
    /// produced by a separate code path.
    pub require_exact_headers: bool,
}

impl Default for TarShardExtractOptions {
    fn default() -> Self {
        Self {
            max_entry_bytes: MAX_TAR_SHARD_BYTES,
            require_exact_headers: true,
        }
    }
}

/// One file successfully extracted from a tar shard, validated and
/// ready to write. The contents have already been read into memory;
/// the path is already joined under the caller-supplied root via
/// `safe_join`.
#[derive(Debug)]
pub struct ExtractedFile {
    /// Wire-supplied relative path (validated, slash-normalized).
    pub rel: String,
    /// Absolute filesystem path. Already inside `dst_root` per
    /// `safe_join` (or `safe_join_named` when the manifest header carried
    /// raw name bytes — contract v7, D-F).
    pub dest_path: PathBuf,
    /// The manifest's raw name bytes, when the name is not valid UTF-8
    /// (contract v7): the only form that names the file on either disk.
    pub raw: Option<Vec<u8>>,
    /// File contents from the tar entry. Length matches
    /// `FileHeader.size` exactly.
    pub contents: Vec<u8>,
    /// mtime to apply, derived from `FileHeader.mtime_seconds` — every
    /// second, 1970's and those before it too (TRANSFER_RULINGS T1).
    /// `None` only where the sink is told not to keep times.
    pub mtime: Option<SystemTime>,
    /// Unix permissions from `FileHeader.permissions`. `None` when
    /// the header carried no perms (`permissions == 0`).
    pub permissions: Option<u32>,
    /// Original size from `FileHeader.size`. Equals `contents.len()`.
    pub size: u64,
    /// Contract-v4 Windows payload metadata, validated before extraction.
    pub windows_metadata: Option<WindowsFileMetadata>,
}

impl ExtractedFile {
    /// manifest-key-display-text: the member's exact name — its text, and
    /// its bytes where it is not text.
    pub fn name(&self) -> crate::entry_name::EntryName {
        crate::entry_name::EntryName::of(&self.rel, self.raw.as_deref())
    }

    /// [`Self::name`], taking the member's own text and bytes.
    pub fn into_name(self) -> crate::entry_name::EntryName {
        crate::entry_name::EntryName::owned(self.rel, self.raw)
    }
}

/// Walk a tar-shard buffer and return validated `ExtractedFile`s
/// ready to write. Does not touch the filesystem itself — callers
/// invoke `write_extracted_file` (or roll their own write loop, e.g.
/// in parallel via rayon) on the returned vec.
pub fn safe_extract_tar_shard(
    buffer: &[u8],
    expected_headers: Vec<FileHeader>,
    dst_root: &Path,
    options: &TarShardExtractOptions,
) -> Result<Vec<ExtractedFile>> {
    // manifest-key-display-text: an archive member is named by its text,
    // and two names that show as one text are two members. Each text keeps
    // its headers in the order they were packed — the packer appends the
    // members of a shard in its header order — so the n-th member of a text
    // is the n-th header of that text, with its own bytes.
    // (`twins` holds a text's later headers, in order — kept apart so the
    // common shard, every text once, pays nothing more than one map.)
    let expected_count = expected_headers.len();
    let mut expected: HashMap<String, FileHeader> = HashMap::with_capacity(expected_count);
    let mut twins: HashMap<String, std::collections::VecDeque<FileHeader>> = HashMap::new();
    for header in expected_headers {
        if expected.contains_key(&header.relative_path) {
            twins
                .entry(header.relative_path.clone())
                .or_default()
                .push_back(header);
        } else {
            expected.insert(header.relative_path.clone(), header);
        }
    }

    let mut out: Vec<ExtractedFile> = Vec::with_capacity(expected_count);

    let mut archive = Archive::new(Cursor::new(buffer));
    let entries = archive.entries().context("reading tar shard entries")?;

    for entry_result in entries {
        let mut entry = entry_result.context("tar shard entry")?;
        let entry_type = entry.header().entry_type();
        if entry_type == EntryType::Directory {
            continue;
        }
        // Reject Symlink/Link/Block/Char/Fifo/GNU-* etc. so a hostile
        // peer can't substitute a special inode for a regular file.
        if entry_type != EntryType::Regular && entry_type != EntryType::Continuous {
            bail!("tar shard contained non-regular entry type {entry_type:?}; only files allowed");
        }

        let raw_path = entry.path().context("tar shard path")?;
        // Route through the canonical helper instead of a blanket
        // `replace('\\', "/")` — the latter destroys literal `\` chars
        // that POSIX legally allows in filenames (e.g. macOS Logic Pro
        // plug-in presets named "1\4 Single.pst"), which would then
        // miss the lookup against the manifest and fail this shard.
        let rel_string = crate::path_posix::relative_path_to_posix(&raw_path);

        let header = expected.remove(&rel_string).ok_or_else(|| {
            eyre!("tar shard produced unexpected entry '{rel_string}' (not in manifest)")
        })?;
        // The next header of this text, if there is one, is the next member
        // of it.
        if let Some(next) = twins
            .get_mut(&rel_string)
            .and_then(std::collections::VecDeque::pop_front)
        {
            expected.insert(rel_string.clone(), next);
        }
        crate::windows_metadata::validate_payload(header.windows_metadata.as_ref())
            .with_context(|| format!("validating Windows metadata for {rel_string:?}"))?;

        // Size validation BEFORE any allocation (R6-F1). The tar
        // header's size and the manifest's FileHeader.size must
        // agree, and the size must be within the configured cap.
        let entry_size = entry.size();
        if entry_size != header.size {
            bail!(
                "tar shard entry '{rel_string}' tar-header size {} does not match \
                 FileHeader size {}",
                entry_size,
                header.size
            );
        }
        if header.size > options.max_entry_bytes {
            bail!(
                "tar shard entry '{rel_string}' size {} exceeds local cap {}",
                header.size,
                options.max_entry_bytes
            );
        }

        // Path validation through the shared chokepoint, then
        // safe_join for the actual filesystem path.
        path_safety::validate_wire_path(&rel_string)
            .with_context(|| format!("validating tar shard entry {rel_string:?}"))?;
        // Contract v7 (D-F): the manifest header's raw name bytes, when
        // present, name the destination; the archive member name is the
        // lossy text and stays the identity only.
        let dest_path = path_safety::safe_join_named(
            dst_root,
            &rel_string,
            header.raw_relative_path.as_deref(),
        )
        .with_context(|| format!("resolving tar shard dest {rel_string:?}"))?;

        // Bounded allocation; pathological size returns AllocError
        // instead of aborting.
        let mut contents: Vec<u8> = Vec::new();
        contents
            .try_reserve_exact(header.size as usize)
            .with_context(|| {
                format!(
                    "allocating buffer for tar entry '{rel_string}' (size {})",
                    header.size
                )
            })?;
        std::io::copy(&mut entry, &mut contents)
            .with_context(|| format!("buffering tar entry {rel_string}"))?;
        if contents.len() as u64 != header.size {
            bail!(
                "tar shard entry '{rel_string}' produced {} bytes; expected {}",
                contents.len(),
                header.size
            );
        }

        // TRANSFER_RULINGS T1: the header's second, whatever it is — at and
        // before 1970 too. Only positive seconds were stamped, and a file
        // of such a time was copied again by every run.
        let mtime = Some(crate::wire_metadata::system_time_of(header.mtime_seconds));
        let permissions = if header.permissions != 0 {
            Some(header.permissions)
        } else {
            None
        };
        let size = header.size;
        let windows_metadata = header.windows_metadata;

        out.push(ExtractedFile {
            rel: rel_string,
            dest_path,
            raw: header.raw_relative_path.clone(),
            contents,
            mtime,
            permissions,
            size,
            windows_metadata,
        });
    }

    if options.require_exact_headers && !expected.is_empty() {
        let missing: Vec<String> = expected.into_keys().collect();
        bail!("tar shard missing expected entries: {missing:?}");
    }

    Ok(out)
}

/// Write one `ExtractedFile` to disk, applying mtime and Unix
/// permissions best-effort. Convenience for the sequential-write
/// case; callers that want parallel writes can inline this in a
/// rayon loop.
pub fn write_extracted_file(file: &ExtractedFile) -> Result<()> {
    if let Some(parent) = file.dest_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    crate::windows_metadata::prepare_destination(&file.dest_path, file.windows_metadata.as_ref())?;
    std::fs::write(&file.dest_path, &file.contents)
        .with_context(|| format!("writing {}", file.dest_path.display()))?;
    crate::windows_metadata::replace_streams(&file.dest_path, file.windows_metadata.as_ref())?;
    // POST_REVIEW_FIXES §1.1: best-effort metadata, but failures
    // must be visible. R42-F1 caught this site as still silent after
    // the first sweep (the then-live pull/push receivers shared it;
    // both died with their drivers at otp-10c, leaving this a
    // convenience wrapper with no production caller).
    if let Some(ft) = file.mtime {
        if let Err(e) = std::fs::set_times(&file.dest_path, FileTimes::new().set_modified(ft)) {
            log::warn!("set mtime on {}: {}", file.dest_path.display(), e);
        }
    }
    #[cfg(unix)]
    if let Some(perms) = file.permissions {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) =
            std::fs::set_permissions(&file.dest_path, std::fs::Permissions::from_mode(perms))
        {
            log::warn!("set permissions on {}: {}", file.dest_path.display(), e);
        }
    }
    crate::windows_metadata::apply_attributes(&file.dest_path, file.windows_metadata.as_ref())?;
    Ok(())
}

/// Write every member of an extracted shard sequentially, containing
/// per-member failures instead of abandoning the rest of the shard
/// (pfc-3). One member the destination refuses is recorded in the
/// returned [`SinkOutcome`] and the members after it still land; a
/// failure the shared classifier reads as root-wide or volume-level
/// (cr-pfc2-1) ends the shard and stays session-fatal.
///
/// This is the sequential counterpart of the sink's parallel writers and
/// classifies through the very same predicate, so the two can never drift
/// on what counts as one member's failure. `bytes_written` counts payload
/// bytes only — [`write_extracted_file`] applies named streams without
/// reporting their size, and no consumer of this path counts them.
///
/// Each member's verdict is taken immediately after that member's own
/// write, not deferred to the fold (cr-pfc3-2): the classifier probes
/// live destination state, so a root that died during one member's write
/// and recovered before the shard finished would otherwise have its
/// root-caused error reclassified as that one member's failure.
pub fn write_extracted_shard(dst_root: &Path, files: &[ExtractedFile]) -> Result<SinkOutcome> {
    let results: Vec<(
        crate::entry_name::EntryName,
        super::sink::ClassifiedMember<()>,
    )> = files
        .iter()
        .map(|file| {
            let written = write_extracted_file(file)
                .map(|()| (file.size, ()))
                .map_err(super::sink::FailedWrite::from);
            (
                file.name(),
                super::sink::classify_shard_member(dst_root, &file.rel, written),
            )
        })
        .collect();
    super::sink::fold_shard_member_results(results, |()| {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor as StdCursor;
    use tar::{Builder, EntryType, Header};
    use tempfile::tempdir;

    fn fh(rel: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: rel.into(),
            size,
            mtime_seconds: 0,
            permissions: 0o644,
            checksum: vec![],
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    fn build_regular_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (rel, data) in entries {
            let mut h = Header::new_gnu();
            h.set_entry_type(EntryType::Regular);
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            builder
                .append_data(&mut h, rel, StdCursor::new(*data))
                .unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn build_archive_with_symlink(rel: &str, link_target: &str) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        builder.append_link(&mut h, rel, link_target).unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn rejects_symlink_entry() {
        let buffer = build_archive_with_symlink("expected.txt", "/etc/passwd");
        let tmp = tempdir().unwrap();
        let err = safe_extract_tar_shard(
            &buffer,
            vec![fh("expected.txt", 0)],
            tmp.path(),
            &TarShardExtractOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-regular entry"));
    }

    #[test]
    fn rejects_size_mismatch_between_tar_and_manifest() {
        let buffer = build_regular_archive(&[("ok.txt", b"hello")]);
        let tmp = tempdir().unwrap();
        let err = safe_extract_tar_shard(
            &buffer,
            vec![fh("ok.txt", 99)], // manifest lies
            tmp.path(),
            &TarShardExtractOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not match"));
    }

    #[test]
    fn rejects_size_above_cap() {
        let buffer = build_regular_archive(&[("big.txt", b"hi")]);
        let tmp = tempdir().unwrap();
        let opts = TarShardExtractOptions {
            max_entry_bytes: 1, // way smaller than tar entry
            require_exact_headers: true,
        };
        let err =
            safe_extract_tar_shard(&buffer, vec![fh("big.txt", 2)], tmp.path(), &opts).unwrap_err();
        assert!(err.to_string().contains("exceeds local cap"));
    }

    #[test]
    fn rejects_unexpected_entry_when_strict() {
        let buffer = build_regular_archive(&[("rogue.txt", b"hi")]);
        let tmp = tempdir().unwrap();
        let err = safe_extract_tar_shard(
            &buffer,
            vec![], // no headers — anything in the tar is unexpected
            tmp.path(),
            &TarShardExtractOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not in manifest"));
    }

    #[test]
    fn rejects_missing_expected_when_strict() {
        let buffer = build_regular_archive(&[("a.txt", b"hi")]);
        let tmp = tempdir().unwrap();
        let err = safe_extract_tar_shard(
            &buffer,
            vec![fh("a.txt", 2), fh("b.txt", 5)],
            tmp.path(),
            &TarShardExtractOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing expected"));
    }

    #[test]
    fn happy_path_returns_extracted_files_with_metadata() {
        let buffer = build_regular_archive(&[("a.txt", b"alpha"), ("b.txt", b"beta")]);
        let tmp = tempdir().unwrap();
        let mut h_a = fh("a.txt", 5);
        h_a.mtime_seconds = 1_577_836_800;
        h_a.permissions = 0o755;
        let h_b = fh("b.txt", 4);
        let extracted = safe_extract_tar_shard(
            &buffer,
            vec![h_a, h_b],
            tmp.path(),
            &TarShardExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(extracted.len(), 2);
        let a = extracted.iter().find(|e| e.rel == "a.txt").unwrap();
        assert_eq!(a.contents, b"alpha");
        assert_eq!(a.size, 5);
        assert!(a.mtime.is_some());
        assert_eq!(a.permissions, Some(0o755));
        let b = extracted.iter().find(|e| e.rel == "b.txt").unwrap();
        assert_eq!(b.contents, b"beta");
        // TRANSFER_RULINGS T1: a header's 0 is 1970 itself, a time like
        // any other, and is stamped — it was taken for "no time".
        assert_eq!(b.mtime, Some(crate::wire_metadata::system_time_of(0)));
    }

    #[test]
    fn write_extracted_file_applies_mtime_and_perms() {
        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("written.txt");
        let f = ExtractedFile {
            rel: "written.txt".into(),
            dest_path: dest.clone(),
            raw: None,
            contents: b"payload".to_vec(),
            mtime: Some(crate::wire_metadata::system_time_of(1_577_836_800)),
            permissions: Some(0o600),
            size: 7,
            windows_metadata: None,
        };
        write_extracted_file(&f).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
        let meta = std::fs::metadata(&dest).unwrap();
        assert_eq!(
            crate::wire_metadata::unix_seconds(meta.modified().unwrap()),
            1_577_836_800
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    fn extracted(dst_root: &Path, rel: &str, contents: &[u8]) -> ExtractedFile {
        ExtractedFile {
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

    /// pfc-3: the sequential shard writer contains one member's failure
    /// and still lands the rest — a regular file where the blocked
    /// member's parent directory belongs is the audit-17 shape.
    #[test]
    fn write_extracted_shard_contains_one_members_failure() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("cache"), b"not a directory").unwrap();

        let files = vec![
            extracted(&dst, "cache/blocked.txt", b"blocked"),
            extracted(&dst, "landed.txt", b"landed"),
        ];
        let outcome =
            write_extracted_shard(&dst, &files).expect("one member's failure is contained");

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].relative_path, "cache/blocked.txt");
        assert!(outcome.file_failed("cache/blocked.txt"));
        assert!(!outcome.file_failed("landed.txt"));
        assert_eq!(std::fs::read(dst.join("landed.txt")).unwrap(), b"landed");
    }

    /// The sequential writer routes through the shared classifier rather
    /// than containing everything: with the destination root itself
    /// unusable, every member fails identically, so the shard stays
    /// session-fatal.
    #[test]
    fn write_extracted_shard_keeps_a_dead_destination_root_fatal() {
        let tmp = tempdir().unwrap();
        let dst_root = tmp.path().join("root-is-a-file");
        std::fs::write(&dst_root, b"not a directory").unwrap();

        let files = vec![extracted(&dst_root, "a.txt", b"a")];
        assert!(
            write_extracted_shard(&dst_root, &files).is_err(),
            "an unusable destination root is session-fatal, not per-member"
        );
    }

    #[test]
    fn rejects_traversal_path_via_tar_header_bytes() {
        // Hand-craft a malicious tar: regular entry with path
        // overwritten to ../escape.txt and checksum recomputed.
        let mut buffer = build_regular_archive(&[("aaaaaaaaa.txt", b"pwn")]);
        let bad_name = b"../escape.txt\0";
        buffer[..bad_name.len()].copy_from_slice(bad_name);
        let mut sum: u32 = 0;
        for (i, b) in buffer[..512].iter().enumerate() {
            if (148..156).contains(&i) {
                sum += 0x20;
            } else {
                sum += *b as u32;
            }
        }
        let chksum = format!("{:06o}\0 ", sum);
        buffer[148..156].copy_from_slice(chksum.as_bytes());

        let tmp = tempdir().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let err = safe_extract_tar_shard(
            &buffer,
            vec![fh("../escape.txt", 3)],
            &dest,
            &TarShardExtractOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("validating"));
        assert!(!dest.parent().unwrap().join("escape.txt").exists());
    }
}
