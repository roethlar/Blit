mod clone;
mod metadata;
mod mmap;
#[cfg(unix)]
mod parents;
pub mod resume;

pub use mmap::mmap_copy_file;
#[cfg(unix)]
pub use resume::{fresh_partial, fresh_partial_ready, make_partial_private};
pub use resume::{
    open_resume_partial, open_resume_partial_held, resume_clone_through, resume_copy_file,
    resume_copy_from, resume_copy_into, resume_copy_through, ResumeCopyOutcome,
};

use crate::buffer::BufferSizer;
use eyre::{eyre, Result};
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;

#[cfg(windows)]
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
#[cfg(windows)]
use crate::copy::windows;

/// Copy a single file with optimal buffer size
pub struct FileCopyOutcome {
    pub bytes_copied: u64,
    pub clone_succeeded: bool,
}

pub fn copy_file(
    src: &Path,
    dst: &Path,
    buffer_sizer: &BufferSizer,
    is_network: bool,
) -> Result<FileCopyOutcome> {
    #[cfg(windows)]
    if !is_network {
        match windows::windows_copyfile(src, dst) {
            Ok(bytes) => {
                let clone_succeeded = windows::take_last_block_clone_success();
                if !clone_succeeded {
                    metadata::preserve_metadata(src, dst)?;
                } else {
                    log::debug!(
                        "block clone preserved metadata automatically for {}",
                        dst.display()
                    );
                }
                return Ok(FileCopyOutcome {
                    bytes_copied: bytes,
                    clone_succeeded,
                });
            }
            Err(err) => {
                log::warn!(
                    "windows_copyfile fallback to streaming copy for {}: {}",
                    src.display(),
                    err
                );
            }
        }
    }

    let result: Result<FileCopyOutcome> = (|| {
        let metadata = fs::metadata(src)?;
        let file_size = metadata.len();

        let buffer_size = buffer_sizer.calculate_buffer_size(file_size, is_network);

        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }

        let parent = dst
            .parent()
            .ok_or_else(|| eyre!("destination has no parent: {}", dst.display()))?;
        fs::create_dir_all(parent)?;

        #[cfg(windows)]
        use std::os::windows::fs::OpenOptionsExt;
        #[cfg(windows)]
        let src_file = {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
                .open(src)?
        };
        // cr-ecm33-6: without waiting, and only a regular file.
        #[cfg(not(windows))]
        let src_file = open_regular(src)?;

        #[cfg(windows)]
        let mut dst_file = {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
                .open(dst)?
        };
        // R58-F11: on macOS, clonefile(2) requires the destination
        // to NOT exist (returns EEXIST otherwise). Pre-fix the
        // unconditional `File::create(dst)` above created an empty
        // file before the clone attempt, so clonefile ALWAYS failed
        // with EEXIST and APFS clones never succeeded. Defer the
        // create to the fallback streaming path; the clone branch
        // doesn't need a pre-existing destination handle.
        #[cfg(target_os = "macos")]
        let dst_file: Option<File> = None;
        #[cfg(all(unix, not(target_os = "macos")))]
        let dst_file = create_regular(dst)?;

        let (total_bytes, clone_succeeded) = {
            #[cfg(windows)]
            {
                let mut clone_success = false;
                if crate::fs_capability::supports_block_clone_same_volume(src, dst)? {
                    match windows::try_block_clone_with_handles(&src_file, &dst_file, file_size)? {
                        windows::BlockCloneOutcome::Cloned => {
                            clone_success = true;
                            log::info!("block clone {} ({} bytes)", dst.display(), file_size);
                        }
                        windows::BlockCloneOutcome::Unsupported { code } => {
                            crate::fs_capability::mark_block_clone_unsupported(src, dst);
                            log::debug!(
                                "block clone unsupported for {} (error code {code}); falling back",
                                dst.display()
                            );
                        }
                        windows::BlockCloneOutcome::PrivilegeUnavailable => {
                            log::trace!(
                                "block clone privilege unavailable for {}; falling back",
                                dst.display()
                            );
                        }
                        windows::BlockCloneOutcome::Failed(err) => {
                            log::debug!(
                                "block clone streaming fallback for {} ({err})",
                                dst.display()
                            );
                        }
                    }
                }
                if clone_success {
                    (file_size, true)
                } else {
                    let copied = clone::sparse_copy_windows(
                        src_file,
                        &mut dst_file,
                        buffer_size,
                        file_size,
                    )?;
                    (copied, false)
                }
            }
            #[cfg(target_os = "macos")]
            {
                let _ = dst_file; // silence unused on this branch (always None)
                                  // R58-F11: try clone primitives FIRST (they need
                                  // dst to not exist), then fall back to streaming
                                  // copy if neither clone succeeded. The streaming
                                  // path creates the destination itself when it
                                  // opens its writer.
                let cloned = clone::attempt_clonefile_macos(src, dst).unwrap_or(false)
                    || clone::attempt_fcopyfile_macos(src, dst).unwrap_or(false);
                if cloned {
                    (file_size, true)
                } else {
                    let dst_for_stream = create_regular(dst)?;
                    let mut reader = BufReader::with_capacity(buffer_size, src_file);
                    let mut writer = BufWriter::with_capacity(buffer_size, dst_for_stream);
                    let n = io::copy(&mut reader, &mut writer)?;
                    writer.flush()?;
                    (n, false)
                }
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let fast_linux =
                    clone::attempt_copy_file_range_linux(&src_file, &dst_file, file_size)
                        .unwrap_or(false)
                        || clone::attempt_sendfile_linux(&src_file, &dst_file, file_size)
                            .unwrap_or(false);
                if fast_linux {
                    (file_size, true)
                } else if let Some(n) =
                    clone::attempt_sparse_copy_unix(&src_file, &dst_file, file_size)?
                {
                    (n, false)
                } else {
                    let mut reader = BufReader::with_capacity(buffer_size, src_file);
                    let mut writer = BufWriter::with_capacity(buffer_size, dst_file);
                    let n = io::copy(&mut reader, &mut writer)?;
                    writer.flush()?;
                    (n, false)
                }
            }
        };
        if !clone_succeeded || !A_CLONE_CARRIES_METADATA {
            metadata::preserve_metadata(src, dst)?;
        }

        Ok(FileCopyOutcome {
            bytes_copied: total_bytes,
            clone_succeeded,
        })
    })();

    result
}

/// Whether a copy that reports a clone carried the file's time and mode
/// with it (local-copy-mode). A clone does — macOS' `clonefile` and
/// `fcopyfile`, a block clone on Windows, where the mode is no part of
/// it. Linux's `copy_file_range` and `sendfile` are reported the same way
/// and carry BYTES AND NOTHING ELSE: a file copied by one was left with
/// the mode it was created with — 644 under the usual mask, whatever its
/// source's. A private file (600) became readable by all, and a program
/// (750) stopped being one. Small files, written from a shard, and every
/// file to or from a daemon kept theirs; `cp` and `rsync` keep them.
const A_CLONE_CARRIES_METADATA: bool = cfg!(not(all(unix, not(target_os = "macos"))));

/// A reader whose failures name the SOURCE (ssc-4): the buffered tails
/// below copy through `io::copy`, whose error could otherwise be either
/// side's; wrapping the source read makes a mid-copy source failure
/// report as `source: read error: …` like every other carrier.
struct SourceRead<R>(R);

impl<R: std::io::Read> std::io::Read for SourceRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0
            .read(buf)
            .map_err(|e| std::io::Error::new(e.kind(), format!("source: read error: {e}")))
    }
}

/// cr-ecm32-3: `path` opened to be read without waiting — a FIFO there,
/// with no one writing it, opens at once instead of waiting for a writer.
/// What was opened is the caller's to check; see [`open_regular`].
pub fn open_to_read(path: &Path) -> std::io::Result<File> {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(libc::O_NONBLOCK);
    }
    open.open(path)
}

/// cr-ecm32-3: `path` opened to be read — without waiting ([`open_to_read`])
/// — and kept only if what was opened is a regular file: a FIFO, or a
/// device, is no file to send or hash. The one opener for a source a
/// transfer reads: the scan's probe, the local copy's, the tar packer's,
/// the checksum's. Opened as any file is, a FIFO waited for a writer, and
/// the transfer with it; a device was read as a file.
pub fn open_regular(path: &Path) -> std::io::Result<File> {
    let file = open_to_read(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// cr-ecm31-4: `dst` made, or opened, to be written from its start —
/// without waiting: a FIFO at the name that no one reads is refused at once
/// — and kept only if what was opened is a regular file: a FIFO with a
/// reader, or a device, is no file to copy into. Opened to be written as
/// any file is, a FIFO waited for a reader, and the transfer with it.
///
/// cr-ecm32-2: not cut on opening — what was opened is checked first, and
/// cut only then, through the handle. Cut on opening, a file the check then
/// refused, or could not make, was left at no length.
///
/// cr-ecm33-5: and what it MADE — where nothing stood — is its own: made, a
/// file whose check then fails is removed, not left behind; one that stood
/// there is left as it was.
///
/// See [`create_regular_within`]: this is it with no destination root.
pub fn create_regular(dst: &Path) -> std::io::Result<File> {
    create_regular_within(dst, None)
}

/// [`create_regular`] for a destination whose root is `within` (canonical).
///
/// cr-ecm35-1 (Unix): a file is made only by a creation that fails if the
/// name is taken — at the name itself, never through a link — and a taken
/// name is opened without making anything: a file gone between the two
/// opens is not made by the second, unrecorded. A link at the name that
/// leads to nothing has the file it names made where it leads, found by
/// the same resolution a resume's partial is (the chain followed as the
/// system follows it, its end within `within`, the directory held): a link
/// out of the destination makes nothing outside it. A refused file it made
/// is removed only while that place still holds it, its handle held.
#[cfg(unix)]
pub fn create_regular_within(dst: &Path, within: Option<&Within>) -> std::io::Result<File> {
    create_regular_with(dst, within, false, &crate::claims::Claimer::none())
}

/// resume-linked-dest-writers (D-2026-11-23-1): [`create_regular_within`] for
/// a write under `--resume`, which does not write through a destination that
/// has a second name. A regular file there with more than one name — a hard
/// link — is removed, only while it is still the file opened, and a fresh
/// private (600) file is made at the empty name by a creation that fails if
/// the name is taken; the other name keeps its bytes. Anything come to the
/// name meanwhile is left as it is, and the write fails. One name, or a file
/// this write made, is written as [`create_regular_within`] writes it
/// (`alone`: only under `--resume`).
///
/// TRANSFER_RULINGS T2: and the file opened is CLAIMED under the name `claim`
/// writes, before anything of it is changed — before it is cut short, before
/// it is replaced — from the look the opener makes of it anyway; where a
/// fresh file replaces it, that one too. A file another name holds is the
/// clash ([`crate::claims::SameFile`], inside the error): nothing of it is
/// touched, not even a file this write made, which the other name's writer
/// has by then.
#[cfg(unix)]
pub(crate) fn create_regular_claimed(
    dst: &Path,
    within: Option<&Within>,
    alone: bool,
    claim: &crate::claims::Claimer,
) -> std::io::Result<File> {
    create_regular_with(dst, within, alone, claim)
}

/// Off Unix: as [`create_regular_within`] — written through (Windows: the
/// opener takes the file there whatever its links, as before; nothing here
/// has been run on Windows to promise otherwise), and claimed by nothing: no
/// look there gives a file's identity (`crate::claims::identity_of`).
#[cfg(not(unix))]
pub(crate) fn create_regular_claimed(
    dst: &Path,
    within: Option<&Within>,
    _alone: bool,
    claim: &crate::claims::Claimer,
) -> std::io::Result<File> {
    let file = create_regular_within(dst, within)?;
    claim.claim(None)?;
    Ok(file)
}

#[cfg(unix)]
fn create_regular_with(
    dst: &Path,
    within: Option<&Within>,
    alone: bool,
    claim: &crate::claims::Claimer,
) -> std::io::Result<File> {
    use std::os::unix::fs::MetadataExt as _;
    let (file, made) = acquire_to_write(dst, within)?;
    // Which file was made, and what it is, from one look at what was opened
    // (TREE_FIDELITY slice 2: one call, where there were two of the same
    // handle): which file it is is had before the look is judged, which may
    // be what fails.
    let found = file.metadata();
    let mine = made
        .as_ref()
        .and_then(|_| found.as_ref().ok())
        .map(identity_of);
    let looked = create_look_fault(dst).and(found).and_then(|found| {
        if found.is_file() {
            Ok(found)
        } else {
            Err(std::io::Error::other(format!(
                "{} is not a regular file",
                dst.display()
            )))
        }
    });
    if let Ok(found) = &looked {
        // TRANSFER_RULINGS T2: claimed first, from this look. Held by
        // another name, it is that name's — left exactly as it is. And (a
        // later retry) a file found there, not made by this write, is
        // written only if it is the entry's own.
        let claimed = if made.is_some() {
            claim.claim_looked(found)
        } else {
            claim.claim_found_looked(found)
        };
        claimed?;
        // resume-linked-dest-writers: a file that stood there with a second
        // name is replaced, under `--resume`, before anything of it is
        // changed — and what replaces it is this write's claim too.
        if alone && made.is_none() && found.nlink() > 1 {
            let seen = resume::Entry::of(found);
            drop(file);
            let resolved =
                crate::copy::resolve_destination(dst, within).map_err(resume::system_error)?;
            let (fresh, ()) = resolved
                .fresh(dst, 0, seen, |made| {
                    made.metadata()
                        .and_then(|found| claim.claim_looked(&found))
                        .map_err(eyre::Report::new)
                })
                .map_err(fresh_failed)?;
            return Ok(fresh);
        }
    }
    let checked = looked.and_then(|_| file.set_len(0));
    if let Err(error) = checked {
        if let Some(at) = made {
            // ci-claim-outlives-file: the file made, its one name removed, is
            // claimed by nobody any more — the system may give its number to
            // the next file made. Its names counted before the removal.
            let had = file.metadata().map(|found| found.nlink());
            let removed = at.remove_if_mine(mine, within);
            if removed.is_ok() && had.is_ok_and(|had| had <= 1) {
                claim.release(mine);
            }
            drop(file);
            if let Err(unremoved) = removed {
                return Err(std::io::Error::other(
                    crate::remote::transfer::sink::LeftInPlace(format!(
                        "{}: {error}; the empty file made at {} could not be removed: {unremoved}",
                        crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE,
                        dst.display()
                    )),
                ));
            }
        }
        return Err(error);
    }
    Ok(file)
}

/// Why a fresh file made in place of a linked destination failed, as the
/// system's error — and, where the fresh file was left behind, saying so by
/// its type (D-2026-11-24-1), which the system's error alone would drop.
#[cfg(unix)]
fn fresh_failed(report: eyre::Report) -> std::io::Error {
    // TRANSFER_RULINGS T2: a clash stays one, by its type.
    if let Some(clash) = crate::claims::same_file_of(&report) {
        return std::io::Error::other(clash.clone());
    }
    if crate::remote::transfer::sink::leaves_in_place(&report) {
        return std::io::Error::other(crate::remote::transfer::sink::LeftInPlace(format!(
            "{report:#}"
        )));
    }
    resume::system_error(report)
}

/// Off Unix: as before — made where nothing stands, else opened, a link
/// written through and what it names made — and a refused file made is
/// removed by name.
#[cfg(not(unix))]
pub fn create_regular_within(dst: &Path, _within: Option<&Within>) -> std::io::Result<File> {
    let options = |make: bool| {
        let mut open = std::fs::OpenOptions::new();
        open.write(true);
        if make {
            open.create_new(true);
        } else {
            open.create(true).truncate(false);
        }
        open
    };
    let (file, made) = match options(true).open(dst) {
        Ok(file) => (file, true),
        Err(taken) if taken.kind() == std::io::ErrorKind::AlreadyExists => {
            (options(false).open(dst)?, false)
        }
        Err(error) => return Err(error),
    };
    let checked = create_look_fault(dst)
        .and_then(|()| file.metadata())
        .and_then(|found| {
            if found.is_file() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "{} is not a regular file",
                    dst.display()
                )))
            }
        })
        .and_then(|()| file.set_len(0));
    if let Err(error) = checked {
        if made {
            drop(file);
            if let Err(unremoved) = std::fs::remove_file(dst) {
                return Err(std::io::Error::other(
                    crate::remote::transfer::sink::LeftInPlace(format!(
                        "{}: {error}; the empty file made at {} could not be removed: {unremoved}",
                        crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE,
                        dst.display()
                    )),
                ));
            }
        }
        return Err(error);
    }
    Ok(file)
}

/// cr-ecm35-1: where a file the opener made stands — at the name itself, or
/// where a link at the name led, in the directory held.
#[cfg(unix)]
enum MadeAt {
    Name(std::path::PathBuf),
    Held(crate::copy::Resolved),
}

#[cfg(unix)]
impl MadeAt {
    /// TREE_FIDELITY slice 2: with a root, by its name in the directory
    /// that holds it — that directory reached beneath the root, never
    /// through a link — and only while it is still `mine` there. By its
    /// path, a directory on the way exchanged since led the look and the
    /// removal wherever it pointed.
    fn remove_if_mine(
        &self,
        mine: Option<(u64, u64)>,
        within: Option<&Within>,
    ) -> std::io::Result<()> {
        match self {
            MadeAt::Name(dst) => {
                match within.and_then(|within| resume::resolve_beneath(within, dst, false)) {
                    Some(resolved) => {
                        let resolved = resolved?;
                        before_a_made_file_is_removed(dst);
                        resolved.remove_if(mine)
                    }
                    None => remove_if_mine(dst, mine),
                }
            }
            MadeAt::Held(resolved) => resolved.remove_if(mine),
        }
    }
}

/// cr-ecm39-5: whether a link stands at `dst` — looked at in the directory
/// the root held leads to (Linux), else by its name. By its name, a link
/// within the root was looked for in whatever had since taken the root's
/// name, not found, and the file it names never made.
#[cfg(unix)]
fn a_link_at(dst: &Path, within: Option<&Within>) -> bool {
    if let Some(within) = within {
        if let Some(resolved) = resume::resolve_beneath(within, dst, false) {
            return resolved.is_ok_and(|resolved| resolved.is_link());
        }
    }
    std::fs::symlink_metadata(dst).is_ok_and(|there| there.file_type().is_symlink())
}

/// The file at `dst` to be written, and where it was made if it was. See
/// [`create_regular_within`].
#[cfg(unix)]
fn acquire_to_write(
    dst: &Path,
    within: Option<&Within>,
) -> std::io::Result<(File, Option<MadeAt>)> {
    let refused = |error: std::io::Error| {
        if error.raw_os_error() == Some(libc::ENXIO) {
            std::io::Error::other(format!(
                "{} is a FIFO no one reads, not a regular file",
                dst.display()
            ))
        } else {
            error
        }
    };
    // A name that keeps changing between the opens is given up on.
    for _ in 0..4 {
        match open_to_write(dst, within, true) {
            Ok(file) => return Ok((file, Some(MadeAt::Name(dst.to_path_buf())))),
            Err(taken) if taken.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(refused(error)),
        }
        between_the_two_opens(dst);
        match open_to_write(dst, within, false) {
            Ok(file) => return Ok((file, None)),
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => {
                // Taken a moment ago, leading to nothing now: a link to
                // nothing, whose file is made where it leads — or a file gone
                // between the opens, and the name is tried again.
                let a_link = a_link_at(dst, within);
                if !a_link {
                    continue;
                }
                // cr-alr1-3: refused in the system's own error, as the open
                // before it was.
                let resolved =
                    crate::copy::resolve_destination(dst, within).map_err(resume::system_error)?;
                match resolved
                    .open(libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NONBLOCK)
                {
                    Ok(file) => return Ok((file, Some(MadeAt::Held(resolved)))),
                    Err(taken) if taken.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(refused(error)),
                }
            }
            Err(error) => return Err(refused(error)),
        }
    }
    Err(std::io::Error::other(format!(
        "{} kept changing while it was opened",
        dst.display()
    )))
}

/// cr-ecm37-1: a transfer's destination root as the transfer holds it — its
/// canonical path, for every check made by path; the name the transfer gave
/// it; and, on Unix, the directory itself, held open from the transfer's
/// start, that every open and every directory made beneath it starts from.
/// Held by its name for each thread, a worker of a later transfer wrote into
/// the directory an earlier one had held, another having since taken its
/// name.
///
/// TREE_FIDELITY D5 (slice 2): held on every Unix — off Linux too, where the
/// kernel has no walk beneath a directory (`openat2`) and every entry is
/// reached from the root a name at a time, never through a link that leads
/// out; and with it, there and wherever the kernel cannot walk so, the
/// parents its entries are in, held for the run (`parents`): the next entry
/// in a directory reached is opened by its name there. Off Linux, opens and
/// the making of directories went by the name, and a link come onto the way
/// between a writer's check and its write was followed.
#[derive(Debug)]
pub struct Within {
    path: std::path::PathBuf,
    /// The root as the transfer named it, and where that name lies beneath
    /// `path` — the part of it not yet made, where `path` is its deepest
    /// made ancestor.
    named: Option<(std::path::PathBuf, std::path::PathBuf)>,
    #[cfg(unix)]
    held: Option<std::sync::Arc<std::os::unix::io::OwnedFd>>,
    #[cfg(unix)]
    parents: parents::Parents,
    /// TREE_FIDELITY D9 (slice 3): the directories made beneath it so far
    /// ([`create_dirs_within`]): each made once, by this transfer.
    made: std::sync::atomic::AtomicU64,
    /// TREE_FIDELITY D3, D5 (`tf-5e`): where the root's own last name was a
    /// link when the root was held — a link a run made AS the root, a source
    /// that is one link — the directory that holds that name, held then, and
    /// the name: where a link made as the root replaces the one standing
    /// there, in that directory and never through it. (The root itself is
    /// held through the link, as a destination typed as a link to a
    /// directory always was.)
    #[cfg(unix)]
    own_name: Option<(
        std::sync::Arc<std::os::unix::io::OwnedFd>,
        std::ffi::CString,
    )>,
}

impl Within {
    /// `root` (canonical), held from now on.
    pub fn hold(root: impl Into<std::path::PathBuf>) -> Self {
        let path = root.into();
        Self {
            #[cfg(unix)]
            held: hold_directory(&path).map(std::sync::Arc::new),
            #[cfg(unix)]
            parents: parents::Parents::default(),
            path,
            named: None,
            made: std::sync::atomic::AtomicU64::new(0),
            #[cfg(unix)]
            own_name: None,
        }
    }

    /// TREE_FIDELITY D12 (slice 2): `root` (canonical) as `directory` holds
    /// it — reached by whoever opened it (a daemon, from its module's root
    /// by descriptor, never through a link), and never looked up again by
    /// its path.
    #[cfg(unix)]
    pub fn held(
        root: impl Into<std::path::PathBuf>,
        directory: std::os::unix::io::OwnedFd,
    ) -> Self {
        Self {
            held: Some(std::sync::Arc::new(directory)),
            parents: parents::Parents::default(),
            path: root.into(),
            named: None,
            made: std::sync::atomic::AtomicU64::new(0),
            own_name: None,
        }
    }

    /// TREE_FIDELITY D12 (slice 2): a daemon's destination root at `path`,
    /// judged by a resolver that keeps it inside `module` — a module's
    /// canonical root — and HELD where it was judged: the deepest part of
    /// `path` that stands, every link on the way resolved, must lie in
    /// `module`; that place, a path with no link in it, is opened from `/`
    /// one name at a time and never through a link, and held. Every entry
    /// is then written beneath that directory, never beneath what `path`
    /// names later; the part of `path` not there yet is made by descriptor
    /// beneath it as the first entry needs it ([`create_dirs_within`]). A
    /// destination that is one file is held by nothing: written by its
    /// name, as [`Self::hold`] holds one. Leading out of `module`: an error
    /// of kind `PermissionDenied`.
    #[cfg(unix)]
    pub fn reach_within(path: &Path, module: &Path) -> std::io::Result<Self> {
        let (canonical, tail) = crate::path_safety::canonical_ancestor_and_tail(path)
            .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
        if !canonical.starts_with(module) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} leads out of the module", path.display()),
            ));
        }
        let held = match crate::held::directory_unlinked(&canonical) {
            Ok(directory) => Some(std::sync::Arc::new(directory)),
            // No directory at its deepest part: a destination that is one
            // file, written by its name.
            Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            held,
            parents: parents::Parents::default(),
            path: canonical,
            own_name: if tail.is_empty() {
                own_name_held(path, Some(module))
            } else {
                None
            },
            named: Some((path.to_path_buf(), tail.iter().collect())),
            made: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The transfer's own name for its root, `named`, lying at `tail`
    /// beneath the canonical root (nothing, when it is that root).
    pub fn named(
        mut self,
        named: impl Into<std::path::PathBuf>,
        tail: impl Into<std::path::PathBuf>,
    ) -> Self {
        let (named, tail) = (named.into(), tail.into());
        // TREE_FIDELITY D3, D5 (`tf-5e`): a root whose own name is a link.
        #[cfg(unix)]
        if tail.as_os_str().is_empty() {
            self.own_name = own_name_held(&named, None);
        }
        self.named = Some((named, tail));
        self
    }

    /// TREE_FIDELITY D3, D5 (`tf-5e`): the root's own name, `at`, in the
    /// directory held that holds it ([`Self::own_name`]) — where the root's
    /// own name was a link when it was held, and `at` names the root by the
    /// transfer's name for it; `None` otherwise.
    #[cfg(unix)]
    pub(crate) fn its_own_name(
        &self,
        at: &Path,
    ) -> Option<(
        std::sync::Arc<std::os::unix::io::OwnedFd>,
        std::ffi::CString,
    )> {
        let (named, tail) = self.named.as_ref()?;
        (named == at && tail.as_os_str().is_empty())
            .then(|| self.own_name.clone())
            .flatten()
    }

    /// The canonical root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// diff-resolve-uncached: whether this root holds a directory, beneath
    /// which every write is made (TREE_FIDELITY slice 2) — never off Unix,
    /// where every write is made by its path, nor where nothing could be
    /// held (a destination that is one file, a root that could not be
    /// opened). What a containment cache may believe turns on it
    /// ([`crate::path_safety::ContainedPathCache`]).
    pub fn holds_a_directory(&self) -> bool {
        #[cfg(unix)]
        {
            self.held.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Test seam (diff-resolve-uncached): `root` with nothing held — every
    /// write by its path, as off Unix.
    #[cfg(all(test, unix))]
    pub(crate) fn unheld(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            held: None,
            parents: parents::Parents::default(),
            path: root.into(),
            named: None,
            made: std::sync::atomic::AtomicU64::new(0),
            own_name: None,
        }
    }

    /// TREE_FIDELITY D9 (slice 3): how many directories have been made
    /// beneath this root so far ([`create_dirs_within`]) — the root's own
    /// missing part among them.
    pub fn directories_made(&self) -> u64 {
        self.made.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One more directory made beneath it.
    pub(crate) fn note_made(&self) {
        self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// This root's held parents bounded at `most` (for the guards).
    #[cfg(all(test, unix))]
    pub(crate) fn with_parents_bound(mut self, most: usize) -> Self {
        self.parents = parents::Parents::bounded(most);
        self
    }

    /// How many parents this root holds now (for the guards).
    #[cfg(all(test, unix))]
    pub(crate) fn parents_held(&self) -> usize {
        self.parents.len()
    }

    /// The directory held — the canonical root, or its deepest part that
    /// stood when it was held — or `None` where none is (a destination that
    /// is one file). TREE_FIDELITY D10 (slice 2): `mirror`'s delete pass
    /// starts from it.
    #[cfg(unix)]
    pub(crate) fn held_directory(&self) -> Option<&std::os::unix::io::OwnedFd> {
        self.held.as_deref()
    }

    /// Where `at` lies beneath the root by its path alone — beneath the name
    /// the transfer gave its root, or beneath the canonical root — or `None`
    /// where it lies beneath neither so. Nothing is looked up, and nothing
    /// remembered: what the path names is the kernel's to find, from the
    /// root held.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn place(&self, at: &Path) -> Option<std::path::PathBuf> {
        if let Some((named, tail)) = &self.named {
            if let Ok(beneath) = at.strip_prefix(named) {
                return Some(if beneath.as_os_str().is_empty() {
                    tail.clone()
                } else {
                    tail.join(beneath)
                });
            }
        }
        at.strip_prefix(&self.path).ok().map(Path::to_path_buf)
    }

    /// `place`, beneath the root held, opened by the kernel's own walk
    /// ([`openat2_beneath`]) — or `ENOSYS` where there is no such walk to be
    /// had: off Linux, and wherever it is switched off ([`kernel_walk_off`]).
    #[cfg(unix)]
    fn kernel_open(
        &self,
        place: &Path,
        flags: libc::c_int,
        mode: u64,
    ) -> std::io::Result<std::os::unix::io::OwnedFd> {
        use std::os::unix::io::AsRawFd as _;
        let Some(held) = self.held.as_ref() else {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
        };
        if kernel_walk_off(&self.path) {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
        }
        openat2_beneath(held.as_raw_fd(), place, flags, mode)
    }
}

/// TREE_FIDELITY D3, D5 (`tf-5e`): where the last name of `path` — a
/// destination's root — is a link, looked at as itself when the root is
/// held: the directory that holds that name, its canonical path (lying in
/// `module`, where one is given) opened from `/` one name at a time and never
/// through a link, held; and the name. `None` where no link stands there, or
/// that directory cannot be held so.
#[cfg(unix)]
fn own_name_held(
    path: &Path,
    module: Option<&Path>,
) -> Option<(
    std::sync::Arc<std::os::unix::io::OwnedFd>,
    std::ffi::CString,
)> {
    use std::os::unix::ffi::OsStrExt as _;
    if !std::fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink()) {
        return None;
    }
    let name = path.file_name()?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).ok()?;
    if module.is_some_and(|module| !parent.starts_with(module)) {
        return None;
    }
    let held = crate::held::directory_unlinked(&parent).ok()?;
    let name = std::ffi::CString::new(name.as_bytes()).ok()?;
    Some((std::sync::Arc::new(held), name))
}

/// Whether an answer from the kernel's walk says only that there is no such
/// walk here — no `openat2` (a kernel before 5.6, or a filter that refuses
/// it), or none at all (off Linux).
#[cfg(unix)]
fn no_kernel_walk(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EPERM))
}

/// TREE_FIDELITY slice 2: whether opens beneath the root at `_root` go
/// without the kernel's walk — always off Linux, which has none; in a build
/// made with `BLIT_DIAG_NO_OPENAT2` set (a diagnostic build, for measuring
/// what a system without it pays; no option of a shipped build); and, under
/// test, where a guard switches it off ([`NO_OPENAT2`], this thread's;
/// [`no_openat2_beneath`], every thread's opens beneath a path).
#[cfg(unix)]
pub(crate) fn kernel_walk_off(_root: &Path) -> bool {
    let off = cfg!(not(target_os = "linux")) || option_env!("BLIT_DIAG_NO_OPENAT2").is_some();
    #[cfg(all(test, target_os = "linux"))]
    let off = off
        || NO_OPENAT2.with(std::cell::Cell::get)
        || NO_OPENAT2_BENEATH
            .lock()
            .is_ok_and(|beneath| beneath.iter().any(|under| _root.starts_with(under)));
    off
}

/// One of the opener's two opens of `dst` to write it, without waiting:
/// `make`, by a creation that fails if the name is taken; else what has the
/// name. cr-ecm36-1, cr-ecm37-1: with a root, made beneath the root the
/// transfer holds — on Linux the kernel's own walk from it refusing any way
/// out (`openat2`, `RESOLVE_BENEATH`): a directory on the way replaced by a
/// link out since cannot lead the open out. Where the kernel cannot walk so
/// (off Linux, no `openat2`), or sees a way out that may lead back in (an
/// absolute link), by the destination's own resolution, its directory held
/// — TREE_FIDELITY D5: off Linux, the parent held for the run, and the name
/// opened in it. Without a root, by the name.
#[cfg(unix)]
pub fn open_to_write(dst: &Path, within: Option<&Within>, make: bool) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    before_a_write_opens(dst);
    if let Some(within) = within {
        match open_beneath(dst, within, make) {
            Beneath::Opened(opened) => return opened,
            Beneath::Resolve => return open_resolved(dst, within, make, true),
            Beneath::ByName => {}
        }
    }
    let mut open = std::fs::OpenOptions::new();
    open.write(true).custom_flags(libc::O_NONBLOCK);
    if make {
        open.create_new(true);
    }
    open.open(dst)
}

#[cfg(all(test, unix))]
pub(crate) type BeforeAWriteOpens = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

/// Test seam (TREE_FIDELITY slice 2): hooks run just before a writer opens
/// an entry it checked — after its check, before its act — each keyed by a
/// path the entry's starts with, on whatever thread the write runs.
/// Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static BEFORE_A_WRITE_OPENS: std::sync::Mutex<
    Vec<(std::path::PathBuf, BeforeAWriteOpens)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
pub(crate) fn before_a_write_opens(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeAWriteOpens> = BEFORE_A_WRITE_OPENS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _dst.starts_with(under))
                    .map(|(_, hook)| std::sync::Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

/// Test helper (TREE_FIDELITY slice 2): before the first open of an entry
/// beneath `root/name` — after its writer's check — that directory is
/// exchanged for a link to `to` (moved aside to `root/name.saved`): the race
/// the held parent closes, made certain.
#[cfg(all(test, unix))]
pub(crate) fn exchange_for_a_link_before_the_write_opens(
    root: &Path,
    name: &str,
    to: &Path,
) -> impl Drop {
    struct Cleared(std::path::PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = BEFORE_A_WRITE_OPENS.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    let (at, saved, to) = (
        root.join(name),
        root.join(format!("{name}.saved")),
        to.to_path_buf(),
    );
    let hook_at = at.clone();
    // Once, however many writers meet it at once: each waits until the link
    // stands.
    let once = std::sync::Once::new();
    BEFORE_A_WRITE_OPENS.lock().expect("write seams").push((
        at.clone(),
        std::sync::Arc::new(move |_: &Path| {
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

/// How an open beneath the root went.
#[cfg(unix)]
enum Beneath {
    /// Opened, or refused, beneath it.
    Opened(std::io::Result<File>),
    /// The kernel cannot open beneath it here: by the destination's own
    /// resolution, the parent held.
    Resolve,
    /// No directory is held — a destination that is one file: by the name.
    ByName,
}

/// [`open_to_write`] beneath the root `within` holds.
#[cfg(unix)]
fn open_beneath(dst: &Path, within: &Within, make: bool) -> Beneath {
    if within.held.is_none() {
        return Beneath::ByName;
    }
    // cr-ecm39-5: a name written as a directory — a `/` after it — is no
    // file, as the name itself says to the system: its place found from the
    // root by its names alone, the `/` was lost and a regular file made.
    if resume::typed_as_directory(dst) {
        return Beneath::Opened(Err(std::io::Error::from_raw_os_error(libc::EISDIR)));
    }
    let place = match within.place(dst) {
        Some(place) if !place.as_os_str().is_empty() => place,
        Some(_) => return Beneath::ByName,
        // Beneath neither name of the root by its path: where its directory
        // lies, by the directory's canonical form.
        None => {
            let Some(name) = dst.file_name() else {
                return Beneath::Opened(Err(std::io::Error::other(format!(
                    "{} names no file",
                    dst.display()
                ))));
            };
            let parent = match dst.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            match std::fs::canonicalize(parent) {
                Ok(directory) => match directory.strip_prefix(within.path()) {
                    Ok(beneath) => beneath.join(name),
                    Err(_) => {
                        return Beneath::Opened(Err(std::io::Error::other(format!(
                            "{} leads out of the destination",
                            dst.display()
                        ))))
                    }
                },
                Err(error) => return Beneath::Opened(Err(error)),
            }
        }
    };
    let mut flags = libc::O_WRONLY | libc::O_NONBLOCK;
    if make {
        flags |= libc::O_CREAT | libc::O_EXCL;
    }
    match within.kernel_open(&place, flags, if make { 0o666 } else { 0 }) {
        Ok(opened) => Beneath::Opened(Ok(File::from(opened))),
        Err(error) if no_kernel_walk(&error) => Beneath::Resolve,
        // cr-ecm37-4: a way out, as the kernel sees every absolute link —
        // one that leads back into the destination among them: opened
        // where the destination's own resolution finds it within, and
        // refused where that leads out. Refused outright, an absolute
        // link to a file within the destination failed a copy it had
        // always taken.
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            Beneath::Opened(open_resolved(dst, within, make, false))
        }
        Err(error) => Beneath::Opened(Err(error)),
    }
}

/// cr-ecm37-1, cr-ecm37-4, cr-ecm38-2: `dst` opened, or made, where the
/// destination's own resolution puts it — from the root the transfer holds,
/// one name at a time ([`resume::resolve_beneath`]); the file opened by its
/// name in the directory reached, never through a link. To be made, the name
/// itself is not followed: what stands there, a link among them, fails the
/// creation.
///
/// TREE_FIDELITY D5 (slice 2): where the kernel cannot walk beneath the root
/// at all (`held_parents`), the directory the name is in is first had as the
/// run holds it ([`resume::held_parent_of`]) and the name opened there, never
/// through a link; only a link AT the name, to be followed, takes the
/// resolution's whole walk.
#[cfg(unix)]
fn open_resolved(
    dst: &Path,
    within: &Within,
    make: bool,
    held_parents: bool,
) -> std::io::Result<File> {
    let mut flags = libc::O_WRONLY | libc::O_NONBLOCK;
    if make {
        flags |= libc::O_CREAT | libc::O_EXCL;
    }
    let mode = if make { 0o666 } else { 0 };
    if held_parents {
        if let Some(Ok(resolved)) = resume::held_parent_of(within, dst) {
            match resolved.open_as(flags, mode) {
                // A link at the name: followed, below, as the resolution
                // follows one.
                Err(error) if !make && error.raw_os_error() == Some(libc::ELOOP) => {}
                opened => return opened,
            }
        }
    }
    let resolved = match resume::resolve_beneath(within, dst, !make) {
        Some(resolved) => resolved?,
        None => resume::resolve_by_path(dst, Some(within.path()), !make)
            .map_err(resume::system_error)?,
    };
    resolved.open_as(flags, mode)
}

/// A directory held to be walked from (to be searched: `O_PATH` on Linux),
/// or `None` where it cannot be: a root that is one file.
#[cfg(unix)]
fn hold_directory(path: &Path) -> Option<std::os::unix::io::OwnedFd> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{FromRawFd as _, OwnedFd};
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `name` is a NUL-terminated path that outlives the call.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            crate::held::TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is an open descriptor nothing else owns.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// Test seam (cr-ecm37-1): this thread's opens beneath a root are told
    /// the kernel has no `openat2`. Production never sets it.
    pub(crate) static NO_OPENAT2: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test seam (TREE_FIDELITY slice 2): every thread's opens beneath a root
/// at or below one of these paths are told the kernel has no `openat2` — a
/// whole session's, its workers' among them, for a guard to run as a system
/// without it runs. Production never sets it.
#[cfg(all(test, target_os = "linux"))]
pub(crate) static NO_OPENAT2_BENEATH: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Each way a destination reaches a place beneath its root, for the guards:
/// the kernel's walk (Linux), and a name at a time — macOS's only way,
/// Linux's without `openat2` — with whether the kernel's walk is to be
/// switched off ([`kernel_walk_switched`]).
#[cfg(all(test, unix))]
pub(crate) const EACH_WAY: &[(&str, bool)] = if cfg!(target_os = "linux") {
    &[("by the kernel's walk", false), ("a name at a time", true)]
} else {
    &[("a name at a time", false)]
};

/// With `off`, the kernel's walk switched off for every thread's opens
/// beneath `root` — a session's workers among them — while the value lives.
#[cfg(all(test, unix))]
pub(crate) fn kernel_walk_switched(root: &Path, off: bool) -> Option<impl Drop> {
    #[cfg(target_os = "linux")]
    return off.then(|| no_openat2_beneath(root));
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, off);
        None::<Box<u8>>
    }
}

/// Switch the kernel's walk off for every open beneath `under` while the
/// guard lives ([`NO_OPENAT2_BENEATH`]).
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn no_openat2_beneath(under: &Path) -> impl Drop {
    struct Cleared(std::path::PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut beneath) = NO_OPENAT2_BENEATH.lock() {
                beneath.retain(|at| at != &self.0);
            }
        }
    }
    // Canonical, as every root held is named.
    let under = std::fs::canonicalize(under).unwrap_or_else(|_| under.to_path_buf());
    NO_OPENAT2_BENEATH
        .lock()
        .expect("no-openat2 seams")
        .push(under.clone());
    Cleared(under)
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// Test seam (openat2-walk-raced): this thread's next walks by the
    /// kernel are answered as walks a rename raced — `EAGAIN`, the call
    /// itself not made — this many times. Production never sets it.
    pub(crate) static OPENAT2_RACED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// How often a walk the kernel could not vouch for is asked again before
/// its `EAGAIN` is the answer (openat2-walk-raced).
#[cfg(target_os = "linux")]
const WALKS_ASKED_AGAIN: u32 = 64;

/// `place`, beneath `directory`, opened with `flags` (and `mode`, for one
/// made) by the kernel's own walk, which refuses any way out of `directory`
/// (`openat2`, `RESOLVE_BENEATH`, no magic links).
///
/// openat2-walk-raced: under `RESOLVE_BENEATH` the kernel answers `EAGAIN`
/// when a rename or a mount ANYWHERE on the machine raced its walk through
/// a `..` — it could not show the walk stayed beneath — and says the call
/// may be made again (openat2(2)). It is, a bounded number of times: such
/// an answer says nothing of the place, and it was a file's failure
/// ("Resource temporarily unavailable") whenever something else on the
/// machine renamed a file at that moment.
#[cfg(target_os = "linux")]
fn openat2_beneath(
    directory: std::os::unix::io::RawFd,
    place: &Path,
    flags: libc::c_int,
    mode: u64,
) -> std::io::Result<std::os::unix::io::OwnedFd> {
    openat2_resolving(
        directory,
        place,
        flags,
        mode,
        libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS,
    )
}

/// Off Linux there is no walk by the kernel beneath a directory: always the
/// answer that says so.
#[cfg(all(unix, not(target_os = "linux")))]
fn openat2_beneath(
    _directory: std::os::unix::io::RawFd,
    _place: &Path,
    _flags: libc::c_int,
    _mode: u64,
) -> std::io::Result<std::os::unix::io::OwnedFd> {
    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
}

/// [`openat2_beneath`], the kernel's walk held to `resolve`
/// (`RESOLVE_*`) — TREE_FIDELITY D2: a source's read refuses every link on
/// the way and at the name too (`RESOLVE_NO_SYMLINKS`). The same seams,
/// the same asking again of a walk a rename raced.
#[cfg(target_os = "linux")]
pub(crate) fn openat2_resolving(
    directory: std::os::unix::io::RawFd,
    place: &Path,
    flags: libc::c_int,
    mode: u64,
    resolve: u64,
) -> std::io::Result<std::os::unix::io::OwnedFd> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{FromRawFd as _, OwnedFd};
    #[cfg(test)]
    if NO_OPENAT2.with(std::cell::Cell::get) {
        return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
    }
    let place = std::ffi::CString::new(place.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `open_how` is plain integers; zero is each field's empty
    // value, and the three the call reads are set below.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = mode;
    how.resolve = resolve;
    let mut asked_again = 0;
    loop {
        #[cfg(test)]
        let raced = OPENAT2_RACED.with(|left| {
            let walks = left.get();
            left.set(walks.saturating_sub(1));
            walks > 0
        });
        #[cfg(not(test))]
        let raced = false;
        let error = if raced {
            std::io::Error::from_raw_os_error(libc::EAGAIN)
        } else {
            // SAFETY: `directory` is open for the call; `place` is a
            // NUL-terminated path and `how` a properly sized `open_how`,
            // both outliving it.
            let opened = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    directory,
                    place.as_ptr(),
                    &how as *const libc::open_how,
                    std::mem::size_of::<libc::open_how>(),
                )
            };
            if opened >= 0 {
                // SAFETY: `opened` is an open descriptor nothing else owns.
                return Ok(unsafe { OwnedFd::from_raw_fd(opened as i32) });
            }
            std::io::Error::last_os_error()
        };
        if error.raw_os_error() == Some(libc::EAGAIN) && asked_again < WALKS_ASKED_AGAIN {
            asked_again += 1;
            std::thread::yield_now();
            continue;
        }
        return Err(error);
    }
}

/// cr-ecm37-1: `directory` and every directory above it that is missing,
/// made. With a root, beneath the root the transfer holds: on Linux each
/// directory found from the root by the kernel's own walk, which refuses
/// any way out, and each missing one made in the one found above it. By its
/// name, a directory on the way that had become a link out of the
/// destination had the missing ones made outside it. Where the kernel
/// cannot walk so — off Linux, TREE_FIDELITY D5 — from the root held a name
/// at a time, each missing one made in the one above it (`mkdirat`), and
/// the one made held for the run's files in it. Without a root, by the name.
///
/// TREE_FIDELITY D9 (slice 3): each directory made is counted on the root
/// ([`Within::directories_made`]).
pub fn create_dirs_within(directory: &Path, within: Option<&Within>) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(within) = within {
        return make_beneath(directory, within);
    }
    match within {
        Some(within) => made_counted(directory, within),
        None => std::fs::create_dir_all(directory),
    }
}

/// TREE_FIDELITY D5 (slice 5): the link `dst` made, holding `target`'s bytes,
/// in the directory that is to hold it — that directory had beneath the root
/// the transfer holds (on Linux by the kernel's own walk refusing any way out;
/// else from the root held a name at a time, links within it walked and a
/// way out refused: [`resume::resolve_beneath`]), and the link made in it by
/// its name (`symlinkat`), which follows no link at the name and never looks
/// at where the new one leads. Without a root held, that directory is had by
/// its path, checked within the destination, and held
/// ([`resume::resolve_by_path`]). By a path looked up again, a directory on
/// the way exchanged for a link out since had the link made outside.
///
/// TREE_FIDELITY D7, D8 (slice 5): with `replacing`, what the comparison
/// found at the name — a link holding another target, or a file — is
/// replaced, in place (D-2026-11-23-1, no staging): looked at again in the
/// held directory, itself; removed there (`unlinkat`) only while it is still
/// what was found and no other source name of this run vouches for it
/// (`claims`, under `name`); and the link made at the empty name. Gone
/// since: the link is made at the empty name. Anything else there now is
/// left ([`NotMade::Changed`]). A cut between the two steps leaves the name
/// empty ([`NotMade::Emptied`]), and the next run makes the link there.
/// Without `replacing`, something standing at the name is the system's
/// `EEXIST` ([`NotMade::Stands`]): nothing is replaced. Made, the link's own
/// identity, looked at in the held directory, is given for its claim.
///
/// [`NotMade`]: crate::link::NotMade
/// [`NotMade::Changed`]: crate::link::NotMade::Changed
/// [`NotMade::Emptied`]: crate::link::NotMade::Emptied
/// [`NotMade::Stands`]: crate::link::NotMade::Stands
///
/// tf-5a mends 2, 3: before the FILE `replacing` names is removed, the held
/// directory's filesystem is asked what it is — every time, for each
/// directory's is its own — and one known to make no links
/// ([`crate::link::filesystem_makes_no_links`]) refuses that link as
/// [`NotMade::FilesystemMakesNone`](crate::link::NotMade::FilesystemMakesNone),
/// nothing removed.
///
/// Ledger F105 (`tf-5l`): `refused` holds the filesystems the run has found
/// to make no links, by the device of the directory a making was refused in
/// (`None`: one whose device could not be told, which holds for every
/// directory). A link whose held directory is on one of them is refused
/// unasked, nothing at its name touched; a making refused as the
/// filesystem's "none" says the device it was refused on.
#[cfg(unix)]
pub(crate) fn make_link_within(
    dst: &Path,
    target: &[u8],
    within: Option<&Within>,
    replacing: Option<crate::link::Replaced>,
    claims: Option<&crate::claims::DestinationClaims>,
    name: &crate::claims::EntryName,
    refused: &std::collections::HashSet<Option<u64>>,
) -> std::result::Result<Option<crate::claims::FileIdentity>, crate::link::NotMade> {
    use crate::link::NotMade;
    let target = std::ffi::CString::new(target)
        .map_err(|_| NotMade::Failed(std::io::Error::from(std::io::ErrorKind::InvalidInput)))?;
    before_a_write_opens(dst);
    // TREE_FIDELITY D3 (`tf-5e`): a link made AS the root — a source that is
    // one link — where a link stood at the root's name when it was held: in
    // the directory that holds that name, held then, never through the link.
    let own_name = within.and_then(|within| within.its_own_name(dst));
    let resolved = match own_name {
        Some((directory, name)) => resume::resolved_in(directory, name),
        None => match within.and_then(|within| resume::resolve_beneath(within, dst, false)) {
            Some(resolved) => resolved.map_err(NotMade::Failed)?,
            None => resume::resolve_by_path(dst, within.map(Within::path), false)
                .map_err(resume::system_error)
                .map_err(NotMade::Failed)?,
        },
    };
    before_a_link_is_made(dst);
    // `tf-5l`: the filesystem of the directory held — by its device — known
    // already to make no links: refused unasked, nothing touched.
    let device = device_seam(dst).or_else(|| resolved.device());
    if refused.contains(&None) || device.is_some_and(|device| refused.contains(&Some(device))) {
        return Err(NotMade::NoLinksHere(device));
    }
    let mut emptied = false;
    if let Some(replacing) = replacing {
        match resolved.look().map_err(NotMade::Failed)? {
            None => {}
            Some(found)
                if found.identity == replacing.identity
                    && if replacing.link {
                        resume::is_link(found.mode)
                    } else {
                        resume::is_regular(found.mode)
                    } =>
            {
                if let Some(claims) = claims {
                    claims
                        .check(Some(found.identity), name)
                        .map_err(NotMade::Clash)?;
                }
                if !replacing.link {
                    let magic = filesystem_seam(dst).or_else(|| filesystem_of(&resolved));
                    if magic.is_some_and(crate::link::filesystem_makes_no_links) {
                        return Err(NotMade::FilesystemMakesNone);
                    }
                }
                resolved.unlink().map_err(NotMade::Failed)?;
                if let Some(claims) = claims {
                    claims.release(found.identity, name);
                }
                emptied = true;
            }
            Some(_) => return Err(NotMade::Changed),
        }
    }
    match resolved.make_link(&target) {
        Ok(()) => Ok(resolved.look().ok().flatten().map(|made| made.identity)),
        Err(error) if emptied && crate::link::filesystem_makes_none(&error) => {
            Err(NotMade::EmptiedNoLinksHere(error, device))
        }
        Err(error) if emptied => Err(NotMade::Emptied(error)),
        Err(error) if crate::link::filesystem_makes_none(&error) => {
            Err(NotMade::NoLinksHere(device))
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(NotMade::Stands(
            resolved.look().ok().flatten().map(|stands| stands.identity),
        )),
        Err(error) => Err(NotMade::Failed(error)),
    }
}

/// tf-5a mend 2: the filesystem the held directory is on, by its number —
/// where the system says (Linux; elsewhere no link is made, and none asked).
#[cfg(unix)]
fn filesystem_of(resolved: &resume::Resolved) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        resolved.filesystem_type()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = resolved;
        None
    }
}

/// Test seam (tf-5a mend 2): what the filesystem of a link at or beneath a
/// path says it is, in place of its own answer — FAT's number, say, on a
/// filesystem that is no FAT. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static FILESYSTEM_SAYS: std::sync::Mutex<Vec<(std::path::PathBuf, i64, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// Test seam (`tf-5l`): the device a link's held directory at or beneath a
/// path is on, in place of its own — for a guard to put two folders of one
/// filesystem on two. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static DEVICE_SAYS: std::sync::Mutex<Vec<(std::path::PathBuf, u64)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn device_seam(_dst: &Path) -> Option<u64> {
    #[cfg(test)]
    {
        if let Ok(says) = DEVICE_SAYS.lock() {
            if let Some((_, device)) = says.iter().find(|(under, _)| _dst.starts_with(under)) {
                return Some(*device);
            }
        }
    }
    None
}

#[cfg(unix)]
fn filesystem_seam(_dst: &Path) -> Option<i64> {
    #[cfg(test)]
    {
        if let Ok(mut says) = FILESYSTEM_SAYS.lock() {
            if let Some((_, magic, asked)) = says
                .iter_mut()
                .find(|(under, _, _)| _dst.starts_with(under))
            {
                *asked += 1;
                return Some(*magic);
            }
        }
    }
    None
}

/// Test seam (TREE_FIDELITY slice 5): hooks run once a link's directory is
/// held and before the link is made in it, keyed by a path the link's starts
/// with — for a guard to exchange that directory. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static BEFORE_A_LINK_IS_MADE: std::sync::Mutex<
    Vec<(std::path::PathBuf, BeforeAWriteOpens)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn before_a_link_is_made(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeAWriteOpens> = BEFORE_A_LINK_IS_MADE
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _dst.starts_with(under))
                    .map(|(_, hook)| std::sync::Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

/// Test seam (TREE_FIDELITY slice 5): a link whose name begins with one of
/// these is refused its making with that `errno` — a filesystem that makes no
/// links (`EPERM`, as FAT's), say — and each refusal counted, for a guard to
/// see how often a run asked. Production never sets it.
#[cfg(all(test, unix))]
pub(crate) static LINK_MAKING_FAULTS: std::sync::Mutex<Vec<(Vec<u8>, i32, usize)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(all(test, unix))]
pub(crate) fn link_making_fault(name: &std::ffi::CStr) -> Option<std::io::Error> {
    let mut faults = LINK_MAKING_FAULTS.lock().ok()?;
    let fault = faults
        .iter_mut()
        .find(|(prefix, _, _)| name.to_bytes().starts_with(prefix))?;
    fault.2 += 1;
    Some(std::io::Error::from_raw_os_error(fault.1))
}

/// While the value lives, every link whose name begins with `prefix` is
/// refused its making with `errno` ([`LINK_MAKING_FAULTS`]); `asked` says how
/// many times a making was asked so far.
#[cfg(all(test, target_os = "linux"))]
pub(crate) struct LinkMakingRefused(Vec<u8>);

#[cfg(all(test, target_os = "linux"))]
impl LinkMakingRefused {
    pub(crate) fn new(prefix: &str, errno: i32) -> Self {
        LINK_MAKING_FAULTS.lock().expect("link-making seams").push((
            prefix.as_bytes().to_vec(),
            errno,
            0,
        ));
        Self(prefix.as_bytes().to_vec())
    }

    pub(crate) fn asked(&self) -> usize {
        LINK_MAKING_FAULTS
            .lock()
            .expect("link-making seams")
            .iter()
            .find(|(prefix, _, _)| prefix == &self.0)
            .map_or(0, |(_, _, asked)| *asked)
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for LinkMakingRefused {
    fn drop(&mut self) {
        if let Ok(mut faults) = LINK_MAKING_FAULTS.lock() {
            faults.retain(|(prefix, _, _)| prefix != &self.0);
        }
    }
}

/// Off Unix no link is made (TREE_FIDELITY D12: a session refuses a link's
/// entry there before it is compared); asked, the answer says so.
#[cfg(not(unix))]
pub(crate) fn make_link_within(
    _dst: &Path,
    _target: &[u8],
    _within: Option<&Within>,
    _replacing: Option<crate::link::Replaced>,
    _claims: Option<&crate::claims::DestinationClaims>,
    _name: &crate::claims::EntryName,
    _refused: &std::collections::HashSet<Option<u64>>,
) -> std::result::Result<Option<crate::claims::FileIdentity>, crate::link::NotMade> {
    Err(crate::link::NotMade::Failed(std::io::Error::from(
        std::io::ErrorKind::Unsupported,
    )))
}

/// `directory` and every missing directory above it made by their names —
/// the standard library's `create_dir_all`, step for step — each made
/// counted on `within` (TREE_FIDELITY D9).
fn made_counted(directory: &Path, within: &Within) -> std::io::Result<()> {
    if directory.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::create_dir(directory) {
        Ok(()) => {
            within.note_made();
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) if directory.is_dir() => return Ok(()),
        Err(error) => return Err(error),
    }
    match directory.parent() {
        Some(parent) => made_counted(parent, within)?,
        None => {
            return Err(std::io::Error::other(format!(
                "failed to create whole tree for {}",
                directory.display()
            )))
        }
    }
    match std::fs::create_dir(directory) {
        Ok(()) => {
            within.note_made();
            Ok(())
        }
        Err(_) if directory.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn make_beneath(directory: &Path, within: &Within) -> std::io::Result<()> {
    let (Some(_), Some(place)) = (within.held.as_ref(), within.place(directory)) else {
        return made_by_name_within(directory, within);
    };
    if place.as_os_str().is_empty() {
        return Ok(());
    }
    // There already, as the common case is: one walk, by the kernel.
    let held_parents =
        match within.kernel_open(&place, crate::held::TO_SEARCH | libc::O_DIRECTORY, 0) {
            Ok(_) => return Ok(()),
            // TREE_FIDELITY D5 (slice 3): nothing at its name, and the
            // directory that is to hold it there — as most a run makes are:
            // that one found by the kernel's own walk beneath the root,
            // which refuses any way out, and the one name made in it.
            Err(error)
                if error.raw_os_error() == Some(libc::ENOENT)
                    && made_in_its_parent(within, &place, directory) =>
            {
                return Ok(())
            }
            Err(error) => no_kernel_walk(&error),
        };
    // cr-ecm38-2: else from the root held, one name at a time — links walked
    // within it, the missing made in the one found above them — whether the
    // kernel cannot walk beneath it (no `openat2`), or sees a link it cannot
    // follow so. By the name, the fallback made them in whatever had taken
    // the root's name since. TREE_FIDELITY D5: where it cannot walk at all,
    // one the run holds already is there, and one made is held.
    resume::make_dirs_beneath(within, &place, directory, held_parents)
}

/// TREE_FIDELITY D5 (slice 3): `place` — beneath the root `within` holds,
/// where the kernel's walk found nothing — made in the directory that is to
/// hold it, when that one stands: found by the kernel's own walk beneath the
/// root (`RESOLVE_BENEATH`, as every open beneath it is), and the last name
/// made in it by `mkdirat`, which never follows a link at the name. False
/// where that cannot be done so — its parent missing too, the name taken
/// since, no such walk here — and nothing was made: the walk a name at a
/// time ([`resume::make_dirs_beneath`]) then makes what is missing, and
/// says what stands in the way. `shown` is the directory as the run names
/// it, for the tests' seam.
#[cfg(unix)]
fn made_in_its_parent(within: &Within, place: &Path, shown: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::AsRawFd as _;
    let (Some(parent), Some(name)) = (place.parent(), place.file_name()) else {
        return false;
    };
    let Ok(name) = std::ffi::CString::new(name.as_bytes()) else {
        return false;
    };
    before_the_parent_is_found(shown);
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(holder) = within.kernel_open(parent, crate::held::TO_SEARCH | libc::O_DIRECTORY, 0)
    else {
        return false;
    };
    // SAFETY: `holder` is open for the call; `name` is one NUL-terminated
    // name that outlives it.
    if unsafe { libc::mkdirat(holder.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
        return false;
    }
    within.note_made();
    true
}

/// Test seam (TREE_FIDELITY slice 3): runs after the kernel's walk found
/// nothing at a directory's place and before the directory to hold it is
/// found. Production never sets it.
#[cfg(all(unix, test))]
pub(crate) static BEFORE_THE_PARENT_IS_FOUND: std::sync::Mutex<
    Vec<(std::path::PathBuf, BeforeAWriteOpens)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn before_the_parent_is_found(_directory: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeAWriteOpens> = BEFORE_THE_PARENT_IS_FOUND
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _directory)
                    .map(|(_, hook)| std::sync::Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_directory);
        }
    }
}

/// `directory` made by its name, once the part of it that stands is found
/// within the root — or above it, on the way to it: the directory that
/// holds a destination that is one file is no way out of it.
#[cfg(unix)]
fn made_by_name_within(directory: &Path, within: &Within) -> std::io::Result<()> {
    let mut standing = directory;
    loop {
        match std::fs::canonicalize(standing) {
            Ok(canonical) => {
                if !canonical.starts_with(within.path()) && !within.path().starts_with(&canonical) {
                    return Err(std::io::Error::other(format!(
                        "{} leads out of the destination",
                        directory.display()
                    )));
                }
                break;
            }
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                match standing.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => standing = parent,
                    _ => break,
                }
            }
            Err(error) => return Err(error),
        }
    }
    made_counted(directory, within)
}

/// Test seam (cr-ecm35-1): runs between the creation that found the name
/// taken and the open of what has it. Production never sets it.
#[cfg(all(unix, test))]
pub(crate) static BETWEEN_THE_TWO_OPENS: std::sync::Mutex<Vec<(std::path::PathBuf, fn(&Path))>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn between_the_two_opens(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<fn(&Path)> = BETWEEN_THE_TWO_OPENS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _dst)
                    .map(|(_, hook)| *hook)
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

#[cfg(unix)]
fn identity_of(found: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (found.dev(), found.ino())
}

/// cr-ecm34-1: remove the file made at `dst` only while the name holds it —
/// `mine`, the file made. One put there since is somebody's, and the name
/// no longer holds this one: nothing of it is there to remove. Made and not
/// known which file it is, it is not removed: what is there cannot be told
/// to be its own.
#[cfg(unix)]
fn remove_if_mine(dst: &Path, mine: Option<(u64, u64)>) -> std::io::Result<()> {
    let Some(mine) = mine else {
        return Err(std::io::Error::other(
            "which file was made could not be told, so what is at the name is not removed",
        ));
    };
    before_a_made_file_is_removed(dst);
    let there = match std::fs::symlink_metadata(dst) {
        Ok(found) => identity_of(&found),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if there != mine {
        return Ok(());
    }
    match std::fs::remove_file(dst) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Test seam (cr-ecm34-1): runs after a made file was refused and before
/// the name is looked at to remove it. Production never sets it.
#[cfg(all(unix, test))]
pub(crate) static BEFORE_A_MADE_FILE_IS_REMOVED: std::sync::Mutex<
    Vec<(std::path::PathBuf, fn(&Path))>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn before_a_made_file_is_removed(_dst: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<fn(&Path)> = BEFORE_A_MADE_FILE_IS_REMOVED
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _dst)
                    .map(|(_, hook)| *hook)
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst);
        }
    }
}

/// Test seam (cr-ecm32-2): the look at a file opened to be written refused
/// (`EIO`), by path. Production never sets it.
#[cfg(test)]
pub(crate) static CREATE_LOOK_FAULTS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn create_look_fault(_dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if CREATE_LOOK_FAULTS
        .lock()
        .is_ok_and(|faults| faults.iter().any(|at| at == _dst))
    {
        return Err(std::io::Error::other("a look that failed"));
    }
    Ok(())
}

/// ssc-4 (SOURCE_SIDE_CONTAINMENT D-C, A12): the local copy cascade on
/// the OPENED source handle. The caller opened `src` once, validated its
/// length against the manifest, and re-stats the same handle afterwards;
/// nothing in here re-opens `src_path` for bytes, so the copy can never
/// land a replacement inode's content under the validated header. The
/// body is bounded to `expected_len` on every buffered path (growth
/// after the pre-check cannot spill), and the platform fast paths take
/// the descriptor: Linux `copy_file_range`/`sendfile`, macOS
/// `fclonefileat`/`fcopyfile` (clone first, into an ABSENT `dst`,
/// R58-F11), Windows block clone with handles (there is no handle-based
/// `CopyFileEx`, so the streaming path is the buffered one). `src_path`
/// is used only for the volume-capability probe and log lines.
pub fn copy_opened(
    src: &File,
    src_path: &Path,
    dst: &Path,
    expected_len: u64,
    buffer_sizer: &BufferSizer,
    is_network: bool,
) -> Result<FileCopyOutcome> {
    use std::io::{Read, Seek, SeekFrom};
    let _ = src_path;
    let buffer_size = buffer_sizer.calculate_buffer_size(expected_len, is_network);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    // Every primitive below reads from the descriptor's current offset.
    (&*src).seek(SeekFrom::Start(0))?;

    let (total_bytes, clone_succeeded) = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let mut dst_file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
                .open(dst)?;
            let mut clone_success = false;
            if !is_network && crate::fs_capability::supports_block_clone_same_volume(src_path, dst)?
            {
                match windows::try_block_clone_with_handles(src, &dst_file, expected_len)? {
                    windows::BlockCloneOutcome::Cloned => {
                        clone_success = true;
                        log::info!("block clone {} ({} bytes)", dst.display(), expected_len);
                    }
                    windows::BlockCloneOutcome::Unsupported { code } => {
                        crate::fs_capability::mark_block_clone_unsupported(src_path, dst);
                        log::debug!(
                            "block clone unsupported for {} (error code {code}); falling back",
                            dst.display()
                        );
                    }
                    windows::BlockCloneOutcome::PrivilegeUnavailable => {
                        log::trace!(
                            "block clone privilege unavailable for {}; falling back",
                            dst.display()
                        );
                    }
                    windows::BlockCloneOutcome::Failed(err) => {
                        log::debug!(
                            "block clone streaming fallback for {} ({err})",
                            dst.display()
                        );
                    }
                }
            }
            if clone_success {
                (expected_len, true)
            } else {
                (&*src).seek(SeekFrom::Start(0))?;
                let copied = clone::sparse_copy_windows(
                    SourceRead(src.take(expected_len)),
                    &mut dst_file,
                    buffer_size,
                    expected_len,
                )?;
                (copied, false)
            }
        }
        #[cfg(target_os = "macos")]
        {
            // Clone first: both primitives need `dst` absent / are
            // whole-file; a post-copy re-stat by the caller catches a
            // size that drifted past the manifest.
            let cloned = clone::attempt_fclonefileat_macos(src, dst).unwrap_or(false) || {
                (&*src).seek(SeekFrom::Start(0))?;
                clone::attempt_fcopyfile_macos_fd(src, dst).unwrap_or(false)
            };
            if cloned {
                (expected_len, true)
            } else {
                (&*src).seek(SeekFrom::Start(0))?;
                let dst_for_stream = create_regular(dst)?;
                let mut reader =
                    BufReader::with_capacity(buffer_size, SourceRead(src.take(expected_len)));
                let mut writer = BufWriter::with_capacity(buffer_size, dst_for_stream);
                let n = io::copy(&mut reader, &mut writer)?;
                writer.flush()?;
                (n, false)
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let dst_file = create_regular(dst)?;
            let fast_linux = clone::attempt_copy_file_range_linux(src, &dst_file, expected_len)
                .unwrap_or(false)
                || {
                    (&*src).seek(SeekFrom::Start(0))?;
                    dst_file.set_len(0)?;
                    clone::attempt_sendfile_linux(src, &dst_file, expected_len).unwrap_or(false)
                };
            if fast_linux {
                (expected_len, true)
            } else {
                (&*src).seek(SeekFrom::Start(0))?;
                dst_file.set_len(0)?;
                if let Some(n) = clone::attempt_sparse_copy_unix(src, &dst_file, expected_len)? {
                    (n, false)
                } else {
                    (&*src).seek(SeekFrom::Start(0))?;
                    dst_file.set_len(0)?;
                    let mut reader =
                        BufReader::with_capacity(buffer_size, SourceRead(src.take(expected_len)));
                    let mut writer = BufWriter::with_capacity(buffer_size, dst_file);
                    let n = io::copy(&mut reader, &mut writer)?;
                    writer.flush()?;
                    (n, false)
                }
            }
        }
    };
    if !clone_succeeded || !A_CLONE_CARRIES_METADATA {
        metadata::preserve_metadata_from_handle(src, dst)?;
    }
    Ok(FileCopyOutcome {
        bytes_copied: total_bytes,
        clone_succeeded,
    })
}

/// cr-ecm15-1: [`copy_opened`] INTO a destination the caller made and
/// holds. Nothing here looks the destination up by its name: every byte,
/// and the time and mode `copy_opened` gives a destination by its path,
/// goes through `made`. A run that keeps what exists (`--ignore-existing`)
/// made the name by a creation that fails if it is taken, dropped what it
/// held, and opened the NAME again to write — truncating whatever had been
/// put there in between.
///
/// On Linux the same cascade as `copy_opened`, on the descriptors; on
/// every other system a buffered copy through what is held (their fast
/// paths go by name, or need the destination absent).
pub fn copy_opened_into(
    src: &File,
    made: &File,
    expected_len: u64,
    buffer_sizer: &BufferSizer,
) -> Result<FileCopyOutcome> {
    use std::io::{Read, Seek, SeekFrom, Write as _};
    let buffer_size = buffer_sizer.calculate_buffer_size(expected_len, false);
    let buffered = |src: &File, made: &File| -> Result<u64> {
        (&*src).seek(SeekFrom::Start(0))?;
        made.set_len(0)?;
        (&*made).seek(SeekFrom::Start(0))?;
        let mut reader =
            std::io::BufReader::with_capacity(buffer_size, SourceRead(src.take(expected_len)));
        let mut writer = std::io::BufWriter::with_capacity(buffer_size, made);
        let n = std::io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        Ok(n)
    };
    (&*src).seek(SeekFrom::Start(0))?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let (total_bytes, clone_succeeded) = {
        let fast_linux =
            clone::attempt_copy_file_range_linux(src, made, expected_len).unwrap_or(false) || {
                (&*src).seek(SeekFrom::Start(0))?;
                made.set_len(0)?;
                clone::attempt_sendfile_linux(src, made, expected_len).unwrap_or(false)
            };
        if fast_linux {
            (expected_len, true)
        } else {
            (&*src).seek(SeekFrom::Start(0))?;
            made.set_len(0)?;
            match clone::attempt_sparse_copy_unix(src, made, expected_len)? {
                Some(n) => (n, false),
                None => (buffered(src, made)?, false),
            }
        }
    };
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let (total_bytes, clone_succeeded) = (buffered(src, made)?, false);
    if !clone_succeeded || !A_CLONE_CARRIES_METADATA {
        metadata::preserve_metadata_into(src, made)?;
    }
    Ok(FileCopyOutcome {
        bytes_copied: total_bytes,
        clone_succeeded,
    })
}

#[cfg(all(test, unix))]
mod own_name_tests {
    use super::*;

    /// TREE_FIDELITY D3, D5 (`tf-5e`): a destination root whose own name is
    /// a link holds the directory that holds that name, where a link made as
    /// the root is made — on a daemon only where that directory lies in the
    /// module: one reached through a link on the way that leads out of it is
    /// not held, though the root it leads back to lies in the module. A root
    /// whose own name is no link holds none.
    #[test]
    fn a_roots_own_name_is_held_only_in_a_directory_of_the_module() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (module, outside) = (base.join("module"), base.join("outside"));
        std::fs::create_dir_all(module.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(module.join("real"), module.join("link")).unwrap();
        std::os::unix::fs::symlink(module.join("real"), outside.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, module.join("away")).unwrap();
        let inside = Within::reach_within(&module.join("link"), &module).unwrap();
        assert!(inside.its_own_name(&module.join("link")).is_some());
        let through = Within::reach_within(&module.join("away/link"), &module).unwrap();
        assert!(
            through.its_own_name(&module.join("away/link")).is_none(),
            "a directory out of the module is not held"
        );
        let plain = Within::reach_within(&module.join("real"), &module).unwrap();
        assert!(plain.its_own_name(&module.join("real")).is_none());
        let local = Within::hold(module.join("real")).named(module.join("link"), "");
        assert!(local.its_own_name(&module.join("link")).is_some());
    }
}

#[cfg(all(test, unix))]
mod mode_tests {
    //! local-copy-mode: every way a file is copied on this machine gives
    //! the destination its source's mode — the fast paths too, which
    //! carry bytes and nothing else.
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// cr-ecm33-6: the exported path-based copies take only a regular file as
    /// their source and do not wait on a FIFO: `/dev/null` is refused by
    /// each, and a FIFO no one writes by `copy_file` at once. Opened as any
    /// file is, `/dev/null` was copied as an empty file, and the FIFO waited
    /// for a writer.
    #[test]
    fn the_path_based_copies_take_only_a_regular_source() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("out.bin");
        let sizer = BufferSizer::default();
        let null = Path::new("/dev/null");
        assert!(copy_file(null, &dst, &sizer, false).is_err(), "copy_file");
        assert!(
            crate::copy::resume_copy_file(null, &dst, 1024).is_err(),
            "resume_copy_file"
        );
        assert!(
            crate::copy::mmap_copy_file(null, &dst).is_err(),
            "mmap_copy_file"
        );
        let at = dir.path().join("pipe.bin");
        let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let (at, dst) = (at.clone(), dir.path().join("from-pipe.bin"));
            std::thread::spawn(move || {
                let sizer = BufferSizer::default();
                let _ = done.send(copy_file(&at, &dst, &sizer, false).is_err());
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("copy_file waited on the FIFO");
        };
        assert!(refused, "a FIFO is no file to copy");
    }

    /// cr-ecm32-3: a source opened to be read does not wait on a FIFO and is
    /// a regular file, or it is refused: a FIFO no one writes, and a device.
    /// Opened as any file is, the FIFO waited for a writer; the device was
    /// read as a file.
    #[test]
    fn a_source_opened_to_be_read_is_a_regular_file_had_without_waiting() {
        let fifo = |at: &std::path::Path| {
            let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        };
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("pipe.bin");
        fifo(&at);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let at = at.clone();
            std::thread::spawn(move || {
                let _ = done.send(open_regular(&at).is_err());
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            // A writer lets the waiting open go, so the test can end.
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the open waited on the FIFO");
        };
        assert!(refused, "a FIFO is no file to read");
        assert!(
            open_regular(std::path::Path::new("/dev/null")).is_err(),
            "a device is no file to read"
        );
    }

    /// cr-ecm32-2: a file opened to be written is checked before it is cut:
    /// a check that fails leaves what stood there whole; one that passes
    /// cuts it, through the handle. Cut on opening, an eleven-byte file was
    /// left at no length.
    #[test]
    fn a_file_opened_to_be_written_is_checked_before_it_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("kept.bin");
        std::fs::write(&at, b"eleven byte").unwrap();
        CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
        let made = create_regular(&at);
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &at);
        assert!(made.is_err(), "its look refused");
        assert_eq!(std::fs::read(&at).unwrap(), b"eleven byte", "left whole");
        let made = create_regular(&at).unwrap();
        assert_eq!(made.metadata().unwrap().len(), 0, "cut once checked");
    }

    /// cr-ecm33-5: a file made where nothing stood, whose check then fails,
    /// is removed: nothing is left at the name. Left, it stood there an
    /// empty file, reported nowhere.
    #[test]
    fn a_file_made_and_then_refused_is_not_left() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("absent.bin");
        CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
        let made = create_regular(&at);
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &at);
        assert!(made.is_err(), "its look refused");
        assert!(!at.exists(), "nothing left at the name");
    }

    /// cr-ecm34-1: through a dangling link at the name, what is made is the
    /// file the link leads to — known to be made, and removed when its look
    /// refuses it; the link stays. Opened by the link's name, the file was
    /// made through it unrecorded, and left there, empty, reported nowhere.
    #[test]
    fn a_file_made_through_a_dangling_link_and_refused_is_not_left() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.bin");
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .extend([link.clone(), target.clone()]);
        let made = create_regular(&link);
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &link && path != &target);
        assert!(made.is_err(), "its look refused");
        assert!(!target.exists(), "nothing made through the link is left");
        assert!(link.is_symlink(), "the link is left as it was");
    }

    /// cr-ecm35-1: a link at the destination that leads out of it, to
    /// nothing, has nothing made outside: the file it names is made where
    /// it leads only within the destination's root. Judged by its lexical
    /// parent, the link passed, and the file was made outside.
    #[test]
    fn a_dangling_link_out_of_the_destination_makes_nothing_outside() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dst");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.join("link.bin");
        std::os::unix::fs::symlink("../outside/new.bin", &link).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let made = create_regular_within(&link, Some(&Within::hold(&root)));
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("new.bin").exists(), "nothing made outside");
        assert!(link.is_symlink(), "the link is left as it was");
    }

    /// cr-ecm36-1 (Linux): the opener's own opens are made beneath the
    /// destination's root: a directory on the way that is a link out of it
    /// — however it came to be one — leads nothing out. By the name, the
    /// creation followed it and made the file outside.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_on_the_way_that_leads_out_makes_nothing_outside() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dst");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink("../outside", root.join("sub")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let made =
            create_regular_within(&root.join("sub").join("f.bin"), Some(&Within::hold(&root)));
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("f.bin").exists(), "nothing made outside");
        let made = open_to_write(
            &root.join("sub").join("g.bin"),
            Some(&Within::hold(&root)),
            true,
        );
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("g.bin").exists(), "nothing made outside");
    }

    /// cr-ecm37-1 (Linux): each transfer writes into the root it holds. A
    /// root replaced at its name — renamed away, another made there — is
    /// written into by a later transfer as the new one, on the same thread;
    /// and the transfer that held the old one keeps to it. Held by its name
    /// for each thread, the later transfer wrote into the retired one.
    #[cfg(target_os = "linux")]
    #[test]
    fn each_transfer_writes_into_the_root_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let retired = dir.path().join("dst.old");
        let first = Within::hold(&root);
        create_regular_within(&root.join("a.bin"), Some(&first)).unwrap();
        std::fs::rename(&root, &retired).unwrap();
        std::fs::create_dir(&root).unwrap();

        let second = Within::hold(&root);
        create_regular_within(&root.join("b.bin"), Some(&second)).unwrap();
        assert!(root.join("b.bin").is_file(), "in the root it holds");
        assert!(
            !retired.join("b.bin").exists(),
            "nothing in the retired one"
        );

        create_regular_within(&root.join("c.bin"), Some(&first)).unwrap();
        assert!(
            retired.join("c.bin").is_file(),
            "the first keeps to its own"
        );
        assert!(!root.join("c.bin").exists());
    }

    /// cr-ecm37-1 (Linux): the directories a write needs are made beneath the
    /// root held, each in the one found above it: a directory on the way
    /// that leads out of the destination has nothing made outside, and one
    /// that leads within — an absolute link among them — has them made where
    /// it leads. By the name, the missing ones were made outside.
    #[cfg(target_os = "linux")]
    #[test]
    fn directories_are_made_beneath_the_held_root_only() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        std::os::unix::fs::symlink("../outside", root.join("sub")).unwrap();
        let within = Within::hold(&root);

        let made = create_dirs_within(&root.join("sub").join("x").join("y"), Some(&within));
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("x").exists(), "nothing made outside");

        create_dirs_within(&root.join("a").join("b"), Some(&within)).unwrap();
        assert!(root.join("a").join("b").is_dir());
        std::os::unix::fs::symlink(root.join("a"), root.join("abs")).unwrap();
        create_dirs_within(&root.join("abs").join("c"), Some(&within)).unwrap();
        assert!(
            root.join("a").join("c").is_dir(),
            "made where the link leads"
        );
    }

    /// TREE_FIDELITY D5 (slice 3, Linux): a directory whose parent stands is
    /// made in that parent as the kernel's walk finds it beneath the root —
    /// one name, by `mkdirat` — and counted. The parent exchanged for a link
    /// out of the destination after the walk found nothing at the place and
    /// before the parent is found: nothing is made outside; the walk a name at
    /// a time then refuses it. By the place's path, it was made outside.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_is_made_in_its_parent_as_the_kernel_finds_it_beneath_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(dir.path().join("dst/p")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let within = Within::hold(&root);
        // The common case: made in its parent, once, and counted.
        create_dirs_within(&root.join("p/new"), Some(&within)).unwrap();
        assert!(root.join("p/new").is_dir());
        assert_eq!(within.directories_made(), 1);
        create_dirs_within(&root.join("p/new"), Some(&within)).unwrap();
        assert_eq!(
            within.directories_made(),
            1,
            "one already there is not made"
        );
        // The race: the parent given away to a link out at that moment.
        let (parent, saved, to) = (root.join("p"), root.join("p.saved"), outside.clone());
        let raced = root.join("p/raced");
        super::BEFORE_THE_PARENT_IS_FOUND.lock().unwrap().push((
            raced.clone(),
            std::sync::Arc::new(move |_: &Path| {
                std::fs::rename(&parent, &saved).unwrap();
                std::os::unix::fs::symlink(&to, &parent).unwrap();
            }),
        ));
        let made = create_dirs_within(&raced, Some(&within));
        super::BEFORE_THE_PARENT_IS_FOUND
            .lock()
            .unwrap()
            .retain(|(at, _)| at != &raced);
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("raced").exists(), "nothing made outside");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(within.directories_made(), 1, "nothing more made");
    }

    /// cr-ecm37-1 (Linux): where the kernel cannot open beneath the root (no
    /// `openat2`), a file is opened, and a directory made, by the
    /// destination's own resolution, its directory held and found within
    /// the root: a directory on the way that leads out has nothing made
    /// outside. By the name, the file was made outside.
    #[cfg(target_os = "linux")]
    #[test]
    fn without_openat2_the_opens_keep_within_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        std::os::unix::fs::symlink("../outside", root.join("sub")).unwrap();
        let within = Within::hold(&root);
        super::NO_OPENAT2.with(|refused| refused.set(true));
        let out = open_to_write(&root.join("sub").join("g.bin"), Some(&within), true);
        let out_directory = create_dirs_within(&root.join("sub").join("z"), Some(&within));
        let inside = create_regular_within(&root.join("f.bin"), Some(&within));
        let inside_directory = create_dirs_within(&root.join("d").join("e"), Some(&within));
        super::NO_OPENAT2.with(|refused| refused.set(false));
        assert!(out.is_err(), "refused: {out:?}");
        assert!(!outside.join("g.bin").exists(), "nothing made outside");
        assert!(out_directory.is_err(), "refused: {out_directory:?}");
        assert!(!outside.join("z").exists(), "nothing made outside");
        assert!(inside.is_ok(), "{inside:?}");
        assert!(root.join("f.bin").is_file());
        assert!(inside_directory.is_ok(), "{inside_directory:?}");
        assert!(root.join("d").join("e").is_dir());
    }

    /// cr-ecm38-2 (Linux): a root held, then renamed away and another
    /// directory made at its name. Returns the dir, the held root, the root's
    /// name (now the other directory) and the retired root's new name.
    #[cfg(target_os = "linux")]
    fn a_root_replaced_at_its_name(
        before: impl FnOnce(&Path),
    ) -> (
        tempfile::TempDir,
        Within,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        before(&root);
        let within = Within::hold(&root);
        let retired = dir.path().join("dst.old");
        std::fs::rename(&root, &retired).unwrap();
        std::fs::create_dir(&root).unwrap();
        (dir, within, root, retired)
    }

    /// cr-ecm38-2 (Linux): where the kernel cannot open beneath the root (no
    /// `openat2`), a file is made in the root the transfer holds, though
    /// another directory has taken its name. By its path, the fallback made
    /// it in that other directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn without_openat2_a_file_is_made_in_the_root_held() {
        let (_dir, within, root, retired) = a_root_replaced_at_its_name(|_| {});
        super::NO_OPENAT2.with(|refused| refused.set(true));
        let made = create_regular_within(&root.join("f.bin"), Some(&within));
        super::NO_OPENAT2.with(|refused| refused.set(false));
        made.unwrap();
        assert!(retired.join("f.bin").is_file(), "in the root held");
        assert!(!root.join("f.bin").exists(), "not in what took its name");
    }

    /// cr-ecm38-2 (Linux): an absolute link within the root is followed from
    /// the root the transfer holds, though another directory has taken the
    /// root's name — the link's path names that other one now. By its path,
    /// the open looked there and failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_is_followed_within_the_root_held() {
        let (_dir, within, root, retired) = a_root_replaced_at_its_name(|root| {
            std::fs::create_dir(root.join("real")).unwrap();
            std::fs::write(root.join("real").join("target.bin"), b"old").unwrap();
            std::os::unix::fs::symlink(root.join("real").join("target.bin"), root.join("link.bin"))
                .unwrap();
        });
        let mut written = open_to_write(&root.join("link.bin"), Some(&within), false).unwrap();
        std::io::Write::write_all(&mut written, b"new").unwrap();
        drop(written);
        assert_eq!(
            std::fs::read(retired.join("real").join("target.bin")).unwrap(),
            b"new"
        );
        assert!(!root.join("link.bin").exists());
    }

    /// cr-ecm38-2 (Linux): the directories a write needs are made in the root
    /// the transfer holds — through an absolute link within it, and where the
    /// kernel cannot walk beneath it — though another directory has taken
    /// its name. By the name, they were made in that other one.
    #[cfg(target_os = "linux")]
    #[test]
    fn directories_are_made_in_the_root_held() {
        let (_dir, within, root, retired) = a_root_replaced_at_its_name(|root| {
            std::fs::create_dir(root.join("a")).unwrap();
            std::os::unix::fs::symlink(root.join("a"), root.join("abs")).unwrap();
        });
        create_dirs_within(&root.join("abs").join("c"), Some(&within)).unwrap();
        assert!(
            retired.join("a").join("c").is_dir(),
            "through the link, in the root held"
        );
        assert!(!root.join("abs").exists() && !root.join("a").exists());

        super::NO_OPENAT2.with(|refused| refused.set(true));
        let made = create_dirs_within(&root.join("x").join("y"), Some(&within));
        super::NO_OPENAT2.with(|refused| refused.set(false));
        made.unwrap();
        assert!(
            retired.join("x").join("y").is_dir(),
            "without openat2, in the root held"
        );
        assert!(!root.join("x").exists());
    }

    /// cr-ecm38-2 (Linux): a resume's fresh partial is made in the root the
    /// transfer holds, though another directory has taken its name. By its
    /// path, it was made in that other one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_resume_partial_is_made_in_the_root_held() {
        let (_dir, within, root, retired) = a_root_replaced_at_its_name(|_| {});
        let partial = crate::copy::fresh_partial(&root.join("p.bin"), 11, Some(&within)).unwrap();
        assert_eq!(partial.metadata().unwrap().len(), 11);
        assert!(retired.join("p.bin").is_file(), "in the root held");
        assert!(!root.join("p.bin").exists());
    }

    /// cr-ecm39-5 (Linux): an absolute link within the destination that names
    /// it by another path — an alias of the root — is followed, as the base
    /// followed it: written through, and a directory made through it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_through_an_alias_of_the_root_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real").join("dst")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("alias")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("real").join("dst")).unwrap();
        let through = dir.path().join("alias").join("dst");
        std::fs::write(root.join("target.bin"), b"old").unwrap();
        std::os::unix::fs::symlink(through.join("target.bin"), root.join("link.bin")).unwrap();
        std::os::unix::fs::symlink(through.join("sub"), root.join("into")).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let within = Within::hold(&root);
        let mut written = open_to_write(&root.join("link.bin"), Some(&within), false).unwrap();
        std::io::Write::write_all(&mut written, b"new").unwrap();
        drop(written);
        assert_eq!(std::fs::read(root.join("target.bin")).unwrap(), b"new");
        create_dirs_within(&root.join("into").join("c"), Some(&within)).unwrap();
        assert!(root.join("sub").join("c").is_dir());
    }

    /// cr-ecm40-5 (Linux): an absolute link within the destination through an
    /// alias of a directory BENEATH the root is followed: written through,
    /// and a directory made through it, with `openat2` and without; through
    /// an alias of a directory outside, refused. Placed by the alias's own
    /// names, no ancestor of it was the root, and the copy failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_through_an_alias_beneath_the_root_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst").join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), dir.path().join("subalias")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), dir.path().join("outalias"))
            .unwrap();
        let through = dir.path().join("subalias");
        std::os::unix::fs::symlink(through.join("target.bin"), root.join("link.bin")).unwrap();
        std::os::unix::fs::symlink(&through, root.join("into")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("outalias").join("x.bin"),
            root.join("out.bin"),
        )
        .unwrap();
        let within = Within::hold(&root);
        for refused in [false, true] {
            std::fs::write(root.join("sub").join("target.bin"), b"old").unwrap();
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let written = open_to_write(&root.join("link.bin"), Some(&within), false);
            let made = create_dirs_within(&root.join("into").join("c"), Some(&within));
            let out = open_to_write(&root.join("out.bin"), Some(&within), false);
            super::NO_OPENAT2.with(|seam| seam.set(false));
            let mut written = written.unwrap_or_else(|e| panic!("no openat2: {refused}: {e}"));
            std::io::Write::write_all(&mut written, b"new").unwrap();
            drop(written);
            assert_eq!(
                std::fs::read(root.join("sub").join("target.bin")).unwrap(),
                b"new",
                "no openat2: {refused}"
            );
            made.unwrap_or_else(|e| panic!("no openat2: {refused}: {e}"));
            assert!(root.join("sub").join("c").is_dir(), "no openat2: {refused}");
            std::fs::remove_dir(root.join("sub").join("c")).unwrap();
            assert!(
                out.is_err(),
                "no openat2: {refused}: out of the destination"
            );
            assert!(!dir.path().join("outside").join("x.bin").exists());
        }
    }

    /// cr-ecm42-4 (Linux): an absolute link within the destination to an
    /// alias of a file beneath the root that is not there yet has the file
    /// made there, with `openat2` and without; an alias of a file outside that
    /// is not there is refused, and nothing made. The alias had no real path,
    /// its outside parent was asked, and the copy failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_to_an_alias_of_a_missing_file_beneath_the_root_has_it_made() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst").join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        std::os::unix::fs::symlink(root.join("sub").join("leaf"), dir.path().join("leafalias"))
            .unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("outside").join("new.bin"),
            dir.path().join("outalias"),
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path().join("leafalias"), root.join("entry")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outalias"), root.join("out.bin")).unwrap();
        let within = Within::hold(&root);
        for refused in [false, true] {
            let _ = std::fs::remove_file(root.join("sub").join("leaf"));
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            // As a copy makes a file not there, then writes it.
            let made = create_regular_within(&root.join("entry"), Some(&within));
            let written =
                made.and_then(|_| open_to_write(&root.join("entry"), Some(&within), false));
            let out = create_regular_within(&root.join("out.bin"), Some(&within));
            super::NO_OPENAT2.with(|seam| seam.set(false));
            let mut written = written.unwrap_or_else(|e| panic!("no openat2: {refused}: {e}"));
            std::io::Write::write_all(&mut written, b"new").unwrap();
            drop(written);
            assert_eq!(
                std::fs::read(root.join("sub").join("leaf")).unwrap(),
                b"new",
                "no openat2: {refused}"
            );
            assert!(
                out.is_err(),
                "no openat2: {refused}: out of the destination"
            );
            assert!(!dir.path().join("outside").join("new.bin").exists());
        }
    }

    /// cr-ecm43-1 (Linux): an alias is followed as the kernel follows it,
    /// the kernel asked the same path for the answer; with `openat2` and
    /// without, to make, to write and to resume. Through an outside alias
    /// whose link asks for a directory — `leaf/`, `leaf/.` — no file is had,
    /// `leaf` there or not, and `leaf` is left as it was; and a chain of
    /// links the kernel refuses (`ELOOP`) is refused, the file at its end
    /// untouched. Resolved by `canonicalize` with a count of its own, the
    /// first wrote over `leaf` and the second truncated it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_is_followed_as_the_kernel_follows_it() {
        // Whether each way refused: to make, to write, to resume.
        let refuses = |entry: &std::path::Path, within: &Within| {
            [
                create_regular_within(entry, Some(within)).is_err(),
                open_to_write(entry, Some(within), false).is_err(),
                super::resume::resolve_destination(entry, Some(within)).is_err(),
            ]
        };
        for refused in [false, true] {
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            for suffix in ["/", "/."] {
                for existing in [true, false] {
                    let dir = tempfile::tempdir().unwrap();
                    std::fs::create_dir_all(dir.path().join("dst").join("sub")).unwrap();
                    let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
                    let leaf = root.join("sub").join("leaf");
                    if existing {
                        std::fs::write(&leaf, b"original").unwrap();
                    }
                    let mut text = leaf.clone().into_os_string();
                    text.push(suffix);
                    std::os::unix::fs::symlink(&text, dir.path().join("alias")).unwrap();
                    let entry = root.join("entry");
                    std::os::unix::fs::symlink(dir.path().join("alias"), &entry).unwrap();
                    let kernel = std::fs::metadata(&entry).unwrap_err().raw_os_error();
                    let what = format!("no openat2: {refused}: {suffix:?}, there: {existing}");
                    assert_eq!(
                        kernel,
                        Some(if existing {
                            libc::ENOTDIR
                        } else {
                            libc::ENOENT
                        }),
                        "{what}"
                    );
                    assert_eq!(refuses(&entry, &Within::hold(&root)), [true; 3], "{what}");
                    // alias-kernel-words: and refused in the kernel's own
                    // word for that path — a name not there followed by `.`
                    // is not there; it was called no directory.
                    assert_eq!(
                        open_to_write(&entry, Some(&Within::hold(&root)), false)
                            .unwrap_err()
                            .raw_os_error(),
                        kernel,
                        "{what}: the kernel's word"
                    );
                    if existing {
                        assert_eq!(std::fs::read(&leaf).unwrap(), b"original", "{what}");
                    } else {
                        assert!(!leaf.exists(), "{what}");
                    }
                }
            }
            // The entry's link, then a chain of outside aliases to the file.
            for (aliases, existing) in [(39, false), (40, false), (42, true)] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(dir.path().join("dst")).unwrap();
                let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
                let leaf = root.join("leaf");
                if existing {
                    std::fs::write(&leaf, b"existing").unwrap();
                }
                let mut link = leaf.clone();
                for n in 0..aliases {
                    let here = dir.path().join(format!("alias{n}"));
                    std::os::unix::fs::symlink(&link, &here).unwrap();
                    link = here;
                }
                let entry = root.join("entry");
                std::os::unix::fs::symlink(&link, &entry).unwrap();
                let kernel_refuses = std::fs::metadata(&entry)
                    .err()
                    .and_then(|error| error.raw_os_error())
                    == Some(libc::ELOOP);
                let what = format!("no openat2: {refused}: {} links", aliases + 1);
                assert_eq!(kernel_refuses, aliases >= 40, "{what}: the kernel's limit");
                let made = create_regular_within(&entry, Some(&Within::hold(&root)));
                assert_eq!(made.is_err(), kernel_refuses, "{what}");
                if existing {
                    assert_eq!(std::fs::read(&leaf).unwrap(), b"existing", "{what}");
                } else {
                    assert_eq!(leaf.exists(), !kernel_refuses, "{what}");
                }
                if kernel_refuses {
                    assert_eq!(refuses(&entry, &Within::hold(&root)), [true; 3], "{what}");
                }
            }
            super::NO_OPENAT2.with(|seam| seam.set(false));
        }
    }

    /// alias-path-too-long (Linux): an alias to a place beneath the root whose
    /// whole path is longer than `PATH_MAX` is followed, as the kernel
    /// follows it a name at a time — to write a file there, and to make one —
    /// with `openat2` and without. Resolved by a path built from `/`, it was
    /// refused, `File name too long`, where the kernel opened it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_to_a_place_deeper_than_a_path_can_say_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        // Eleven names of 200 bytes, twice over: 4,400 bytes below the root.
        let half: std::path::PathBuf = (0..11).map(|_| "d".repeat(200)).collect();
        let middle = root.join(&half);
        std::fs::create_dir_all(&middle).unwrap();
        let short = dir.path().join("short");
        std::os::unix::fs::symlink(&middle, &short).unwrap();
        let deep = short.join(&half);
        std::fs::create_dir_all(&deep).unwrap();
        assert!(
            root.join(&half).join(&half).as_os_str().len() > libc::PATH_MAX as usize,
            "deeper than a path can say"
        );
        std::fs::write(deep.join("leaf"), b"old").unwrap();
        std::os::unix::fs::symlink(deep.join("leaf"), root.join("entry")).unwrap();
        std::os::unix::fs::symlink(deep.join("new"), root.join("made")).unwrap();
        let within = Within::hold(&root);
        for refused in [false, true] {
            std::fs::write(deep.join("leaf"), b"old").unwrap();
            let _ = std::fs::remove_file(deep.join("new"));
            // The kernel opens it.
            drop(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(root.join("entry"))
                    .expect("the kernel's own open"),
            );
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let written = open_to_write(&root.join("entry"), Some(&within), false);
            let made = create_regular_within(&root.join("made"), Some(&within)).map(|_| ());
            super::NO_OPENAT2.with(|seam| seam.set(false));
            let mut written = written.unwrap_or_else(|e| panic!("no openat2: {refused}: {e}"));
            std::io::Write::write_all(&mut written, b"new").unwrap();
            drop(written);
            assert_eq!(
                std::fs::read(deep.join("leaf")).unwrap(),
                b"new",
                "no openat2: {refused}"
            );
            made.unwrap_or_else(|e| panic!("no openat2: {refused}: to make one: {e}"));
            assert!(deep.join("new").exists(), "no openat2: {refused}");
        }
    }

    /// cr-alr1-2 (Linux): an alias into a directory of the destination whose
    /// link names directories not there yet has them made beneath the root —
    /// as a copy makes the directories a file needs — and the file made and
    /// written there, with `openat2` and without; to write it before they are
    /// made is refused in the kernel's own word (`ENOENT`). One whose missing
    /// directories lie outside has nothing made there. Resolved with only a
    /// last name allowed not to be there, the alias was refused (`ENOENT`)
    /// and the file failed, where it had been copied before.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_directories_an_alias_names_are_made_beneath_the_root() {
        for refused in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("dst").join("existing")).unwrap();
            std::fs::create_dir_all(dir.path().join("outside")).unwrap();
            let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
            let elsewhere = dir.path().join("elsewhere");
            std::os::unix::fs::symlink(root.join("existing"), &elsewhere).unwrap();
            std::os::unix::fs::symlink(elsewhere.join("new").join("sub"), root.join("entry"))
                .unwrap();
            let outalias = dir.path().join("outalias");
            std::os::unix::fs::symlink(dir.path().join("outside"), &outalias).unwrap();
            std::os::unix::fs::symlink(outalias.join("new").join("sub"), root.join("out")).unwrap();
            let file = root.join("entry").join("child").join("file");
            let what = format!("no openat2: {refused}");
            let kernel = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&file)
                .unwrap_err()
                .raw_os_error();
            assert_eq!(kernel, Some(libc::ENOENT), "{what}: the kernel's own open");
            let within = Within::hold(&root);
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let early = create_regular_within(&file, Some(&within)).map(|_| ());
            let made = create_dirs_within(file.parent().unwrap(), Some(&within));
            let opened = made
                .as_ref()
                .map_err(|e| std::io::Error::new(e.kind(), e.to_string()))
                .and_then(|()| create_regular_within(&file, Some(&within)));
            let out = create_dirs_within(&root.join("out").join("child"), Some(&within));
            super::NO_OPENAT2.with(|seam| seam.set(false));
            assert_eq!(
                early.unwrap_err().raw_os_error(),
                kernel,
                "{what}: before they are made"
            );
            made.unwrap_or_else(|e| panic!("{what}: made: {e}"));
            let mut opened = opened.unwrap_or_else(|e| panic!("{what}: opened: {e}"));
            std::io::Write::write_all(&mut opened, b"new").unwrap();
            drop(opened);
            assert_eq!(
                std::fs::read(root.join("existing/new/sub/child/file")).unwrap(),
                b"new",
                "{what}: where the alias leads"
            );
            assert!(out.is_err(), "{what}: out of the destination: {out:?}");
            assert!(
                !dir.path().join("outside").join("new").exists(),
                "{what}: nothing made outside"
            );
        }
    }

    /// cr-alr1-4 (Linux): the file an alias leads to is had in the directory
    /// the alias's resolution reached, held — though that directory is
    /// renamed, and another put at its name with a file of the same name,
    /// before the walk goes on — to write (cut on opening, as a copy cuts
    /// it), and to resume; with `openat2` and without. Given back as names and
    /// walked again from the root, the copy cut short the file of the other
    /// directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_is_had_in_the_directory_it_reached() {
        for refused in [false, true] {
            for resume in [false, true] {
                let what = format!("no openat2: {refused}, resume: {resume}");
                let dir = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(dir.path().join("dst").join("sub")).unwrap();
                let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
                std::fs::write(root.join("sub").join("leaf"), b"reached").unwrap();
                std::os::unix::fs::symlink(root.join("sub").join("leaf"), dir.path().join("alias"))
                    .unwrap();
                let entry = root.join("entry");
                std::os::unix::fs::symlink(dir.path().join("alias"), &entry).unwrap();
                let reached = {
                    use std::os::unix::fs::MetadataExt as _;
                    let leaf = std::fs::metadata(root.join("sub").join("leaf")).unwrap();
                    (leaf.dev(), leaf.ino())
                };
                {
                    let root = root.clone();
                    super::resume::AFTER_AN_ALIAS_IS_PLACED.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move || {
                            std::fs::rename(root.join("sub"), root.join("sub.old")).unwrap();
                            std::fs::create_dir(root.join("sub")).unwrap();
                            std::fs::write(root.join("sub").join("leaf"), b"another's").unwrap();
                        }));
                    });
                }
                let within = Within::hold(&root);
                super::NO_OPENAT2.with(|seam| seam.set(refused));
                let had = if resume {
                    super::resume::resolve_destination(&entry, Some(&within))
                        .map_err(|e| std::io::Error::other(format!("{e:#}")))
                        .and_then(|resolved| resolved.look())
                        .map(|seen| Some(seen.map(|seen| seen.identity)))
                } else {
                    create_regular_within(&entry, Some(&within)).map(|mut file| {
                        std::io::Write::write_all(&mut file, b"new").unwrap();
                        None
                    })
                };
                super::NO_OPENAT2.with(|seam| seam.set(false));
                let placed = super::resume::AFTER_AN_ALIAS_IS_PLACED
                    .with(|hook| hook.borrow_mut().take())
                    .is_none();
                assert!(placed, "{what}: the alias was placed");
                let had = had.unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(
                    std::fs::read(root.join("sub").join("leaf")).unwrap(),
                    b"another's",
                    "{what}: the other directory's file is left as it was"
                );
                if let Some(seen) = had {
                    assert_eq!(seen, Some(reached), "{what}: had where it was reached");
                } else {
                    assert_eq!(
                        std::fs::read(root.join("sub.old").join("leaf")).unwrap(),
                        b"new",
                        "{what}: written where it was reached"
                    );
                }
            }
        }
    }

    /// cr-alr1-3 (Linux): an alias whose link asks for a directory — a `/` or
    /// `/.` after its text, on the link at the name (outer) or on the link
    /// outside it (inner) — is refused in the kernel's own word, the kernel
    /// asked the same path: to write as its plain open says — `ENOENT` for a
    /// name not there, `ENOTDIR` for a file, `EISDIR` for a directory — and,
    /// for `/.`, to make as its creating open says the same; with `openat2`
    /// and without; nothing made, nothing changed. The outer link's text was
    /// judged before the lookup, `ENOTDIR` whatever stood there; and the
    /// creation's retry gave its error back as one of no kind.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_asking_for_a_directory_is_refused_in_the_kernels_word() {
        let open = |at: &Path, create: bool| {
            std::fs::OpenOptions::new()
                .write(true)
                .create(create)
                .truncate(false)
                .open(at)
                .err()
                .and_then(|error| error.raw_os_error())
        };
        for refused in [false, true] {
            for suffix in ["/", "/."] {
                for outer in [false, true] {
                    for leaf in ["absent", "file", "dir"] {
                        let what = format!(
                            "no openat2: {refused}: {suffix:?} on the {} link, to {leaf}",
                            if outer { "outer" } else { "inner" }
                        );
                        let dir = tempfile::tempdir().unwrap();
                        std::fs::create_dir_all(dir.path().join("dst").join("sub").join("dir"))
                            .unwrap();
                        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
                        std::fs::write(root.join("sub").join("file"), b"kept").unwrap();
                        let target = root.join("sub").join(leaf);
                        let alias = dir.path().join("alias");
                        let entry = root.join("entry");
                        let with = |path: &Path| {
                            let mut text = path.as_os_str().to_owned();
                            text.push(suffix);
                            std::path::PathBuf::from(text)
                        };
                        if outer {
                            std::os::unix::fs::symlink(&target, &alias).unwrap();
                            std::os::unix::fs::symlink(with(&alias), &entry).unwrap();
                        } else {
                            std::os::unix::fs::symlink(with(&target), &alias).unwrap();
                            std::os::unix::fs::symlink(&alias, &entry).unwrap();
                        }
                        let (kernel_open, kernel_make) = (open(&entry, false), open(&entry, true));
                        assert!(
                            !root.join("sub").join("absent").exists(),
                            "{what}: the kernel"
                        );
                        let within = Within::hold(&root);
                        super::NO_OPENAT2.with(|seam| seam.set(refused));
                        let opened = open_to_write(&entry, Some(&within), false);
                        let made = create_regular_within(&entry, Some(&within));
                        let resumed =
                            crate::copy::open_resume_partial(&entry, None, 4, Some(&within));
                        super::NO_OPENAT2.with(|seam| seam.set(false));
                        assert_eq!(
                            opened.err().and_then(|e| e.raw_os_error()),
                            kernel_open,
                            "{what}: to write"
                        );
                        let made = made.err().and_then(|e| e.raw_os_error());
                        if suffix == "/." {
                            assert_eq!(made, kernel_make, "{what}: to make");
                        } else {
                            // The kernel's creating open says `EISDIR` of
                            // any name a `/` follows; refused here too.
                            assert!(made.is_some(), "{what}: to make: {made:?}");
                        }
                        assert!(resumed.is_err(), "{what}: to resume");
                        // No root held: the destination's resolution by its
                        // path, in the same word.
                        let by_path = super::resume::resolve_destination(&entry, None)
                            .err()
                            .map(super::resume::system_error)
                            .and_then(|e| e.raw_os_error());
                        assert_eq!(by_path, kernel_open, "{what}: no root held");
                        assert!(!root.join("sub").join("absent").exists(), "{what}");
                        assert_eq!(
                            std::fs::read(root.join("sub").join("file")).unwrap(),
                            b"kept",
                            "{what}"
                        );
                        assert!(root.join("sub").join("dir").is_dir(), "{what}");
                    }
                }
            }
        }
    }

    /// cr-alr1-5 (Linux): a link at `at` to `target` owned by another user —
    /// one of this user's subordinate ids, in a user namespace of its own
    /// (`unshare -r --map-auto`, then `chown -h`) — or `false` where none
    /// can be made here (no `unshare`, no subordinate ids, no user
    /// namespaces, or a namespace already, as `fold-run.sh` is).
    #[cfg(target_os = "linux")]
    fn a_link_of_another_user(target: &Path, at: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let made = std::process::Command::new("unshare")
            .args(["-r", "--map-auto", "sh", "-c"])
            .arg(r#"ln -s "$1" "$2" && chown -h 1:1 "$2""#)
            .arg("sh")
            .arg(target)
            .arg(at)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        // SAFETY: `geteuid` takes nothing and cannot fail.
        let me = unsafe { libc::geteuid() };
        made && std::fs::symlink_metadata(at).is_ok_and(|link| link.uid() != me)
    }

    /// cr-alr1-5 (Linux): a link the kernel will not follow — another user's,
    /// in a directory any may write that keeps what each owns (sticky):
    /// `fs.protected_symlinks` — is not followed; the kernel is asked the
    /// same path for the answer. Where it refuses (`EACCES`) — the link the
    /// last of a path, or the last of such a link's text: an alias's link
    /// outside the root, a dangling one, a link at the name within it — to
    /// write, to make and to resume are refused in its word, the file left
    /// as it was and nothing made; where it follows — such a link on the way,
    /// which it does not judge — they are not refused, and write where it
    /// does. With `openat2` and without, and with no root held. Its text read
    /// and followed by the walk alone, the copy wrote through a link the
    /// kernel refused to follow.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_the_kernel_will_not_follow_is_not_followed() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(top.join("dst").join("sub")).unwrap();
        let root = top.join("dst");
        let leaf = root.join("sub").join("leaf");
        std::fs::write(&leaf, b"kept").unwrap();
        let (outside, inside) = (top.join("sticky"), root.join("sticky"));
        for sticky in [&outside, &inside] {
            std::fs::create_dir(sticky).unwrap();
            std::fs::set_permissions(sticky, std::fs::Permissions::from_mode(0o1777)).unwrap();
        }
        let made = [
            (leaf.clone(), outside.join("alias")),
            (root.join("sub").join("new"), outside.join("absent")),
            (root.join("sub"), outside.join("dalias")),
            (Path::new("../sub/leaf").to_path_buf(), inside.join("link")),
            (Path::new("../sub").to_path_buf(), inside.join("dlink")),
        ]
        .iter()
        .all(|(target, at)| a_link_of_another_user(target, at));
        if !made {
            eprintln!("no link of another user can be made here: the guard stands down");
            return;
        }
        std::os::unix::fs::symlink(outside.join("alias"), root.join("entry")).unwrap();
        std::os::unix::fs::symlink(outside.join("absent"), root.join("made")).unwrap();
        std::os::unix::fs::symlink(outside.join("dalias").join("leaf"), root.join("through"))
            .unwrap();
        // Each path, and whether the kernel refuses it.
        let cases = [
            (root.join("entry"), true),
            (root.join("made"), true),
            (inside.join("link"), true),
            (inside.join("dlink").join("leaf"), false),
            (root.join("through"), false),
        ];
        let kernel = |at: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(at)
                .err()
                .and_then(|error| error.raw_os_error())
        };
        let refusing: Vec<bool> = cases
            .iter()
            .map(|(at, _)| kernel(at) == Some(libc::EACCES))
            .collect();
        if refusing.iter().all(|refuses| !refuses) {
            eprintln!(
                "the kernel follows every link here (fs.protected_symlinks off): the guard stands down"
            );
            return;
        }
        for ((at, refuses), kernel_refuses) in cases.iter().zip(&refusing) {
            assert_eq!(kernel_refuses, refuses, "the kernel: {}", at.display());
        }
        let within = Within::hold(&root);
        let resumed = |at: &Path, within: Option<&Within>| {
            super::resume::resolve_destination(at, within)
                .map(|_| ())
                .map_err(|error| {
                    error
                        .downcast_ref::<std::io::Error>()
                        .and_then(std::io::Error::raw_os_error)
                })
        };
        for refused in [false, true] {
            for (at, refuses) in &cases {
                let what = format!("no openat2: {refused}: {}", at.display());
                super::NO_OPENAT2.with(|seam| seam.set(refused));
                let opened = open_to_write(at, Some(&within), false).map(|mut file| {
                    file.set_len(0).unwrap();
                    std::io::Write::write_all(&mut file, b"new").unwrap();
                });
                let written = std::fs::read(&leaf).unwrap();
                std::fs::write(&leaf, b"kept").unwrap();
                let created = create_regular_within(at, Some(&within)).map(|_| ());
                let resume = resumed(at, Some(&within));
                super::NO_OPENAT2.with(|seam| seam.set(false));
                if *refuses {
                    let word =
                        |result: std::io::Result<()>| result.err().and_then(|e| e.raw_os_error());
                    assert_eq!(word(opened), Some(libc::EACCES), "{what}: to write");
                    assert_eq!(word(created), Some(libc::EACCES), "{what}: to make");
                    assert_eq!(resume, Err(Some(libc::EACCES)), "{what}: to resume");
                    assert_eq!(written, b"kept", "{what}: left as it was");
                    assert_eq!(std::fs::read(&leaf).unwrap(), b"kept", "{what}: not cut");
                    assert!(
                        !root.join("sub").join("new").exists(),
                        "{what}: nothing made"
                    );
                } else {
                    opened.unwrap_or_else(|e| panic!("{what}: to write: {e}"));
                    assert_eq!(written, b"new", "{what}: written where the kernel writes");
                    created.unwrap_or_else(|e| panic!("{what}: to make: {e}"));
                    assert_eq!(resume, Ok(()), "{what}: to resume");
                    std::fs::write(&leaf, b"kept").unwrap();
                }
            }
        }
        // No root held: the destination's resolution by its path.
        for (at, refuses) in &cases[..2] {
            assert!(*refuses);
            assert_eq!(
                resumed(at, None),
                Err(Some(libc::EACCES)),
                "{}",
                at.display()
            );
        }
    }

    /// cr-alr1-4 (Linux): an alias's resolution goes back up (`..`) only into
    /// the directory it came down through: one moved out of the destination
    /// after it was entered has its `..` outside, and the alias is refused —
    /// nothing written there, nor where its names lead — with `openat2` and
    /// without. Taken for the one above it, the place held lay outside the
    /// destination.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_goes_up_only_into_the_directory_it_came_down_through() {
        for refused in [false, true] {
            let what = format!("no openat2: {refused}");
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("dst").join("a").join("b")).unwrap();
            std::fs::create_dir_all(dir.path().join("outside")).unwrap();
            let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
            let outside = std::fs::canonicalize(dir.path().join("outside")).unwrap();
            std::fs::write(root.join("a").join("leaf"), b"within").unwrap();
            std::fs::write(outside.join("leaf"), b"theirs").unwrap();
            let mut text = root.join("a").join("b").into_os_string();
            text.push("/../leaf");
            std::os::unix::fs::symlink(&text, dir.path().join("alias")).unwrap();
            let entry = root.join("entry");
            std::os::unix::fs::symlink(dir.path().join("alias"), &entry).unwrap();
            {
                let (root, outside) = (root.clone(), outside.clone());
                super::resume::BEFORE_AN_ALIAS_GOES_UP.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        std::fs::rename(root.join("a").join("b"), outside.join("b")).unwrap();
                    }));
                });
            }
            let within = Within::hold(&root);
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let opened = open_to_write(&entry, Some(&within), false).map(|mut file| {
                std::io::Write::write_all(&mut file, b"new").unwrap();
            });
            super::NO_OPENAT2.with(|seam| seam.set(false));
            let went_up = super::resume::BEFORE_AN_ALIAS_GOES_UP
                .with(|hook| hook.borrow_mut().take())
                .is_none();
            assert!(went_up, "{what}: the alias went up");
            assert!(opened.is_err(), "{what}: refused");
            assert_eq!(
                std::fs::read(outside.join("leaf")).unwrap(),
                b"theirs",
                "{what}"
            );
            assert_eq!(
                std::fs::read(root.join("a").join("leaf")).unwrap(),
                b"within",
                "{what}"
            );
        }
    }

    /// cr-ecm41-4 (Linux): an absolute link within the destination to an
    /// alias of a regular FILE beneath the root is followed — written
    /// through, with `openat2` and without — and an alias of a file outside
    /// is refused. Its real path passed over as no directory, the alias's
    /// outside parent was asked, and the copy failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_to_an_alias_of_a_file_beneath_the_root_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst").join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        std::fs::write(dir.path().join("outside").join("theirs.bin"), b"theirs").unwrap();
        std::os::unix::fs::symlink(
            root.join("sub").join("file.bin"),
            dir.path().join("filealias"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("outside").join("theirs.bin"),
            dir.path().join("outalias"),
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path().join("filealias"), root.join("entry")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outalias"), root.join("out.bin")).unwrap();
        let within = Within::hold(&root);
        for refused in [false, true] {
            std::fs::write(root.join("sub").join("file.bin"), b"old").unwrap();
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let written = open_to_write(&root.join("entry"), Some(&within), false);
            let out = open_to_write(&root.join("out.bin"), Some(&within), false);
            super::NO_OPENAT2.with(|seam| seam.set(false));
            let mut written = written.unwrap_or_else(|e| panic!("no openat2: {refused}: {e}"));
            std::io::Write::write_all(&mut written, b"new").unwrap();
            drop(written);
            assert_eq!(
                std::fs::read(root.join("sub").join("file.bin")).unwrap(),
                b"new",
                "no openat2: {refused}"
            );
            assert!(
                out.is_err(),
                "no openat2: {refused}: out of the destination"
            );
            assert_eq!(
                std::fs::read(dir.path().join("outside").join("theirs.bin")).unwrap(),
                b"theirs"
            );
        }
    }

    /// cr-ecm39-5 (Linux): a name written as a directory is no file, with
    /// `openat2` and without: nothing is made. Its place found by its names
    /// alone, a regular file was made at it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_written_as_a_directory_is_no_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let within = Within::hold(&root);
        for refused in [false, true] {
            super::NO_OPENAT2.with(|seam| seam.set(refused));
            let made = create_regular_within(&root.join("x/"), Some(&within));
            super::NO_OPENAT2.with(|seam| seam.set(false));
            assert!(made.is_err(), "no openat2: {refused}: {made:?}");
            assert!(
                !root.join("x").exists(),
                "no openat2: {refused}: nothing made"
            );
        }
    }

    /// cr-ecm39-5 (Linux): a link within the root to nothing has its file made
    /// where it leads in the root the transfer holds, though another
    /// directory has taken the root's name. Looked for by its name, the link
    /// was not found, and the file never made.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dangling_link_is_filled_in_the_root_held() {
        let (_dir, within, root, retired) = a_root_replaced_at_its_name(|root| {
            std::os::unix::fs::symlink("missing.bin", root.join("link.bin")).unwrap();
        });
        create_regular_within(&root.join("link.bin"), Some(&within)).unwrap();
        assert!(
            retired.join("missing.bin").is_file(),
            "made where the link leads"
        );
        assert!(
            retired.join("link.bin").is_symlink(),
            "the link is left as it was"
        );
        assert!(!root.join("missing.bin").exists());
    }

    /// cr-ecm39-6 (Linux): a path 72 directories deep. Returns the dir, the
    /// held root and the path of a file at the bottom.
    #[cfg(target_os = "linux")]
    fn a_deep_path() -> (tempfile::TempDir, Within, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let mut deep = root.clone();
        for _ in 0..72 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let within = Within::hold(&root);
        (dir, within, deep.join("f.bin"))
    }

    /// cr-ecm39-6 (Linux): where the walk from the held root serves — no
    /// `openat2` here — it holds one directory at a time, however deep the
    /// path. Holding every directory on the way, a path 72 deep ran out of
    /// descriptors under a limit of 64.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_deep_walk_holds_one_directory_at_a_time() {
        let (_dir, within, file) = a_deep_path();
        super::resume::WALK_HELD.with(|(now, most)| most.set(now.get()));
        super::NO_OPENAT2.with(|refused| refused.set(true));
        let resolved = super::resume::resolve_beneath(&within, &file, true).expect("held");
        super::NO_OPENAT2.with(|refused| refused.set(false));
        resolved.unwrap();
        let most = super::resume::WALK_HELD.with(|(_, most)| most.get());
        assert!(most <= 2, "held {most} at once");
    }

    /// openat2-walk-raced: a walk the kernel answers `EAGAIN` — a rename
    /// somewhere raced it — is asked again, and the place is opened; one
    /// raced without end is still that error, after a bounded number of
    /// walks. It was returned at the first: a file failed with "Resource
    /// temporarily unavailable" because another process renamed something.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_walk_a_rename_raced_is_asked_again() {
        use std::os::unix::io::AsRawFd as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let held = File::open(dir.path()).unwrap();
        let walk = || {
            super::openat2_beneath(
                held.as_raw_fd(),
                Path::new("sub"),
                libc::O_PATH | libc::O_DIRECTORY,
                0,
            )
        };
        match walk() {
            Err(error)
                if matches!(error.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EPERM)) =>
            {
                eprintln!("no openat2 here ({error}): nothing to ask again");
                return;
            }
            plain => drop(plain.expect("a plain walk")),
        }

        super::OPENAT2_RACED.with(|left| left.set(3));
        let opened = walk();
        assert_eq!(
            super::OPENAT2_RACED.with(std::cell::Cell::get),
            0,
            "each raced walk was asked again"
        );
        opened.expect("opened by the walk that was not raced");

        super::OPENAT2_RACED.with(|left| left.set(u32::MAX));
        let refused = walk();
        let left = super::OPENAT2_RACED.with(|left| left.replace(0));
        assert_eq!(
            refused.err().and_then(|error| error.raw_os_error()),
            Some(libc::EAGAIN),
            "raced without end, it is still the kernel's answer"
        );
        assert_eq!(
            u32::MAX - left,
            super::WALKS_ASKED_AGAIN + 1,
            "and asked a bounded number of times"
        );
    }

    /// cr-ecm39-6 (Linux): an ordinary path is found by the kernel's own walk
    /// beneath the root, the held-root walk not taken at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_ordinary_path_is_walked_by_the_kernel() {
        let (_dir, within, file) = a_deep_path();
        // cr-ecm40-7: only where the kernel can walk beneath the root — a
        // host without `openat2` leaves the walk to serve, and
        // `a_deep_walk_holds_one_directory_at_a_time` is its guard.
        // cr-ecm41-6: asked of the kernel by a call of the guard's own, and
        // only its absence stands the guard down. Asked by the code's own
        // call, any failure of it — a broken call — was taken for absence.
        {
            use std::os::unix::io::AsRawFd as _;
            let held = within.held.as_ref().expect("held").as_raw_fd();
            // SAFETY: `open_how` is plain integers; zero is each field's
            // empty value, and the two the probe needs are set below.
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
            how.resolve = libc::RESOLVE_BENEATH;
            // SAFETY: `held` is open for the call; the path is NUL-terminated
            // and `how` a properly sized `open_how`, both outliving it.
            let probed = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    held,
                    c".".as_ptr(),
                    &how as *const libc::open_how,
                    std::mem::size_of::<libc::open_how>(),
                )
            };
            if probed < 0 {
                let error = std::io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ENOSYS) | Some(libc::EPERM) => {
                        eprintln!(
                            "no openat2 here ({error}): the kernel's walk is not what serves"
                        );
                        return;
                    }
                    _ => panic!("openat2 refused a plain call: {error}"),
                }
            }
            // SAFETY: `probed` is an open descriptor nothing else owns.
            drop(unsafe {
                <std::os::unix::io::OwnedFd as std::os::unix::io::FromRawFd>::from_raw_fd(
                    probed as i32,
                )
            });
        }
        super::resume::WALK_HELD.with(|(now, most)| most.set(now.get()));
        let before = super::resume::WALK_HELD.with(|(now, _)| now.get());
        super::resume::resolve_beneath(&within, &file, true)
            .expect("held")
            .unwrap();
        let most = super::resume::WALK_HELD.with(|(_, most)| most.get());
        assert_eq!(most, before, "the walk was not taken");
    }

    /// cr-ecm37-4 (Linux): an absolute link that leads within the
    /// destination is followed, as it always was — to a file, and as a
    /// directory on the way — and one that leads out is still refused.
    /// Opened beneath the root, the kernel took every absolute link for a
    /// way out, and the copy failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_link_within_the_destination_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(dir.path().join("dst").join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let target = root.join("real").join("target.bin");
        std::fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink(&target, root.join("link.bin")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("into")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();

        let mut through =
            open_to_write(&root.join("link.bin"), Some(&Within::hold(&root)), false).unwrap();
        std::io::Write::write_all(&mut through, b"new").unwrap();
        drop(through);
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(
            root.join("link.bin").is_symlink(),
            "the link is left as it was"
        );

        create_regular_within(
            &root.join("into").join("made.bin"),
            Some(&Within::hold(&root)),
        )
        .unwrap();
        assert!(root.join("real").join("made.bin").is_file());

        let made =
            create_regular_within(&root.join("out").join("f.bin"), Some(&Within::hold(&root)));
        assert!(made.is_err(), "refused: {made:?}");
        assert!(!outside.join("f.bin").exists(), "nothing made outside");
    }

    /// cr-ecm35-1: a chain of links to nothing as long as the system follows
    /// — 40 on Linux, 32 on macOS (cr-ecm36-8) — has its file made at the
    /// end. The opener's own resolution refused it.
    #[test]
    fn a_chain_of_forty_links_to_nothing_has_its_file_made() {
        let longest = super::resume::MAX_FOLLOWED_LINKS;
        let tmp = tempfile::tempdir().unwrap();
        // ci-macos-links: the chain the only links on the way — a temporary
        // directory on macOS lies under `/var`, itself a link (to
        // `/private/var`), and the system counts that one too: 33.
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        for n in 1..=longest {
            let next = if n == longest {
                "target.bin".to_string()
            } else {
                format!("l{}", n + 1)
            };
            std::os::unix::fs::symlink(next, dir.join(format!("l{n}"))).unwrap();
        }
        let made = create_regular(&dir.join("l1"));
        assert!(made.is_ok(), "{made:?}");
        assert!(dir.join("target.bin").is_file());
    }

    /// cr-ecm35-1: a taken name is opened without making anything: a file
    /// gone between the two opens is made by a creation that fails if the
    /// name is taken, and so known to be made — removed when its look
    /// refuses it. Made by the second open, it was recorded as one that
    /// stood there, and left.
    #[test]
    fn a_file_gone_between_the_opens_is_made_only_exclusively() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("was.bin");
        std::fs::write(&at, b"there a moment ago").unwrap();
        BETWEEN_THE_TWO_OPENS
            .lock()
            .unwrap()
            .push((at.clone(), |at| {
                let _ = std::fs::remove_file(at);
            }));
        CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
        let made = create_regular(&at);
        BETWEEN_THE_TWO_OPENS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &at);
        assert!(made.is_err(), "its look refused");
        assert!(!at.exists(), "what it made is not left");
    }

    /// cr-ecm34-1: a file made and refused is removed only while the name
    /// holds it. One put there since — before the name was looked at to
    /// remove it — is somebody's, and is kept.
    #[test]
    fn a_file_put_where_a_refused_one_was_made_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("absent.bin");
        CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
        BEFORE_A_MADE_FILE_IS_REMOVED
            .lock()
            .unwrap()
            .push((at.clone(), |at| {
                let theirs = at.with_extension("theirs");
                std::fs::write(&theirs, b"theirs").unwrap();
                std::fs::rename(&theirs, at).unwrap();
            }));
        let made = create_regular(&at);
        CREATE_LOOK_FAULTS
            .lock()
            .unwrap()
            .retain(|path| path != &at);
        BEFORE_A_MADE_FILE_IS_REMOVED
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        assert!(made.is_err(), "its look refused");
        assert_eq!(std::fs::read(&at).unwrap(), b"theirs", "somebody's, kept");
    }

    #[test]
    fn a_copied_file_has_its_sources_mode_however_it_was_copied() {
        let dir = tempfile::tempdir().unwrap();
        // More than one block, so that the fast paths are the ones taken.
        let data = vec![0x5Au8; 256 * 1024];
        for mode in [0o600, 0o640, 0o750] {
            let src = dir.path().join(format!("src-{mode:o}"));
            std::fs::write(&src, &data).unwrap();
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(mode)).unwrap();
            let mode_of =
                |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            let sizer = BufferSizer::default();

            let by_path = dir.path().join(format!("by-path-{mode:o}"));
            copy_file(&src, &by_path, &sizer, false).unwrap();
            assert_eq!(mode_of(&by_path), mode, "copy_file, {mode:o}");

            let opened = File::open(&src).unwrap();
            let by_handle = dir.path().join(format!("by-handle-{mode:o}"));
            copy_opened(&opened, &src, &by_handle, data.len() as u64, &sizer, false).unwrap();
            assert_eq!(mode_of(&by_handle), mode, "copy_opened, {mode:o}");
            assert_eq!(std::fs::read(&by_handle).unwrap(), data);

            let into = dir.path().join(format!("into-{mode:o}"));
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&into)
                .unwrap();
            copy_opened_into(&opened, &made, data.len() as u64, &sizer).unwrap();
            assert_eq!(mode_of(&into), mode, "copy_opened_into, {mode:o}");
            assert_eq!(std::fs::read(&into).unwrap(), data);
        }
    }
}

#[cfg(test)]
mod fallback_tests {
    //! audit-6 item 7: copy_file's fast-path → fallback chain. A truly
    //! exhaustive "force every primitive down to the buffered streaming
    //! tail" test would need a production injection seam (the chain is
    //! inlined and cfg-gated per OS); see the note on the macOS test for
    //! why the buffered tail isn't deterministically reachable here
    //! without one. These cover end-to-end correctness plus a real
    //! fallback transition with no production change.
    use super::*;
    use crate::buffer::BufferSizer;

    /// ssc-4 (D-C, A12): `copy_opened` copies the inode it was handed —
    /// after the path is atomically replaced, the destination holds the
    /// opened file's bytes — and is bounded to `expected_len` on the
    /// buffered path (a file that grew past the manifest cannot spill).
    #[test]
    fn copy_opened_copies_the_opened_inode_and_bounds_to_expected_len() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let other = dir.path().join("other.bin");
        let dst = dir.path().join("dst.bin");
        let data: Vec<u8> = (0u8..=255).cycle().take(120_000).collect();
        std::fs::write(&src, &data).unwrap();
        std::fs::write(&other, vec![0x77u8; 120_000]).unwrap();
        let opened = File::open(&src).unwrap();
        // The path now names a different inode.
        std::fs::rename(&other, &src).unwrap();

        let outcome = copy_opened(
            &opened,
            &src,
            &dst,
            data.len() as u64,
            &BufferSizer::default(),
            false,
        )
        .unwrap();
        assert_eq!(outcome.bytes_copied, data.len() as u64);
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            data,
            "the opened inode's bytes, not the replacement's"
        );

        // Bounded: ask for fewer bytes than the file holds on the
        // buffered path (a pre-existing dst defeats the clone primitives
        // on macOS; on Linux the descriptor primitives take the bound).
        let dst2 = dir.path().join("dst2.bin");
        std::fs::write(&dst2, b"stale").unwrap();
        let outcome =
            copy_opened(&opened, &src, &dst2, 1_000, &BufferSizer::default(), false).unwrap();
        assert!(outcome.bytes_copied <= data.len() as u64);
        let got = std::fs::read(&dst2).unwrap();
        assert!(
            got.len() == 1_000 || outcome.clone_succeeded,
            "buffered copies are bounded to expected_len (got {} bytes, clone={})",
            got.len(),
            outcome.clone_succeeded
        );
        assert_eq!(&got[..1_000.min(got.len())], &data[..1_000.min(got.len())]);
    }

    /// Whatever fast path applies on this platform, the copy must be
    /// byte-identical and report the right size.
    #[test]
    fn copy_file_produces_byte_identical_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        let data: Vec<u8> = (0u8..=255).cycle().take(100_000).collect();
        std::fs::write(&src, &data).unwrap();

        let outcome = copy_file(&src, &dst, &BufferSizer::default(), false).unwrap();
        assert_eq!(outcome.bytes_copied, data.len() as u64);
        assert_eq!(std::fs::read(&dst).unwrap(), data);
    }

    /// macOS: `clonefile(2)` returns `EEXIST` when the destination already
    /// exists, so a pre-existing dst deterministically forces the FIRST
    /// fast-path hop (clonefile) to fail. `fcopyfile` (opened with
    /// truncate, not COPYFILE_EXCL) then overwrites and the copy must
    /// still be byte-identical — exercising a genuine fallback transition
    /// in the chain with no production seam.
    ///
    /// Forcing all the way to the buffered streaming tail would require
    /// fcopyfile to ALSO fail, which has no benign deterministic trigger;
    /// that tail needs a production injection seam to test directly
    /// (flagged for a follow-up if full-chain coverage is wanted).
    #[cfg(target_os = "macos")]
    #[test]
    fn copy_file_falls_back_to_fcopyfile_when_clonefile_cannot_apply() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        let data: Vec<u8> = (0u8..=200).cycle().take(50_000).collect();
        std::fs::write(&src, &data).unwrap();
        // Pre-create dst so clonefile hits EEXIST and the chain advances.
        std::fs::write(&dst, b"stale pre-existing contents").unwrap();

        let outcome = copy_file(&src, &dst, &BufferSizer::default(), false).unwrap();
        assert_eq!(outcome.bytes_copied, data.len() as u64);
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            data,
            "the fallback copy must overwrite the stale dst with src content"
        );
        // The load-bearing assertion: clonefile failed (EEXIST), so a
        // true clone_succeeded proves the NEXT fast path (fcopyfile)
        // handled the copy — not the buffered streaming tail (which sets
        // clone_succeeded = false). Without this the test would also pass
        // if fcopyfile were broken and the copy silently fell through to
        // buffered, leaving the intended hop unpinned.
        assert!(
            outcome.clone_succeeded,
            "after clonefile EEXIST, fcopyfile must handle the copy (clone_succeeded), \
             not the buffered tail"
        );
    }
}

#[cfg(all(test, unix))]
mod held_parent_tests {
    //! TREE_FIDELITY D5 (slice 2): a destination's writers open, make and
    //! look beneath the root they hold — on every Unix, by the kernel's walk
    //! where there is one (Linux) and a name at a time where there is none
    //! (macOS; Linux without `openat2`), the parents of what they write held
    //! for the run.
    use super::*;
    use std::os::unix::fs::symlink;

    /// Each way of reaching a place beneath the root: the kernel's walk
    /// (Linux), and a name at a time — the only way off Linux, Linux's
    /// without `openat2`.
    fn each_way(mut check: impl FnMut(&str)) {
        #[cfg(target_os = "linux")]
        check("by the kernel's walk");
        #[cfg(target_os = "linux")]
        super::NO_OPENAT2.with(|no| no.set(true));
        check("a name at a time");
        #[cfg(target_os = "linux")]
        super::NO_OPENAT2.with(|no| no.set(false));
    }

    /// A destination root `dst` (canonical) and, beside it, `outside`.
    fn tree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dst")).unwrap();
        std::fs::create_dir_all(dir.path().join("outside")).unwrap();
        let root = std::fs::canonicalize(dir.path().join("dst")).unwrap();
        let outside = std::fs::canonicalize(dir.path().join("outside")).unwrap();
        (dir, root, outside)
    }

    /// The race the held parent closes: a writer's directory, made and held,
    /// then exchanged for a link out of the destination before the next file
    /// in it is opened. Nothing is written outside — and nothing in the
    /// directory exchanged away either, for the place no longer leads there.
    /// Beside it, nothing exchanged, the file lands.
    #[test]
    fn a_directory_exchanged_for_a_link_after_it_was_held_is_not_written_through() {
        each_way(|way| {
            let (_dir, root, outside) = tree();
            let within = Within::hold(&root);
            create_dirs_within(&root.join("d"), Some(&within)).unwrap();
            drop(create_regular_within(&root.join("d/first.bin"), Some(&within)).unwrap());
            assert!(root.join("d/first.bin").is_file(), "{way}");
            std::fs::rename(root.join("d"), root.join("d.saved")).unwrap();
            symlink(&outside, root.join("d")).unwrap();
            let refused = create_regular_within(&root.join("d/second.bin"), Some(&within));
            assert!(refused.is_err(), "{way}: {refused:?}");
            let made = create_dirs_within(&root.join("d/below"), Some(&within));
            assert!(made.is_err(), "{way}: {made:?}");
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{way}: nothing outside"
            );
            assert!(
                !root.join("d.saved/second.bin").exists(),
                "{way}: nor in the directory exchanged away"
            );
            // The control: nothing exchanged.
            create_dirs_within(&root.join("e/f"), Some(&within)).unwrap();
            drop(create_regular_within(&root.join("e/f/x.bin"), Some(&within)).unwrap());
            drop(open_to_write(&root.join("e/f/x.bin"), Some(&within), false).unwrap());
            assert!(root.join("e/f/x.bin").is_file(), "{way}");
        });
    }

    /// The same at the moment between the held parent's look and its open
    /// (the seam runs after the writer's check): what is opened is in the
    /// directory the look found — never through the link come since.
    #[test]
    fn a_directory_exchanged_just_before_the_open_is_never_written_through() {
        each_way(|way| {
            let (_dir, root, outside) = tree();
            let within = Within::hold(&root);
            create_dirs_within(&root.join("d"), Some(&within)).unwrap();
            let _seam = exchange_for_a_link_before_the_write_opens(&root, "d", &outside);
            let opened = create_regular_within(&root.join("d/f.bin"), Some(&within));
            assert!(
                std::fs::symlink_metadata(root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{way}: the seam ran"
            );
            assert!(opened.is_err(), "{way}: {opened:?}");
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{way}: nothing outside"
            );
        });
    }

    /// A link within the destination on the way is still gone through, as
    /// it always was (TREE_FIDELITY D7), and its directory held as itself.
    #[test]
    fn a_link_within_the_destination_is_still_gone_through() {
        each_way(|way| {
            let (_dir, root, _outside) = tree();
            std::fs::create_dir(root.join("real")).unwrap();
            symlink("real", root.join("alias")).unwrap();
            let within = Within::hold(&root);
            create_dirs_within(&root.join("alias"), Some(&within)).unwrap();
            for name in ["a.bin", "b.bin"] {
                drop(
                    create_regular_within(&root.join("alias").join(name), Some(&within))
                        .unwrap_or_else(|e| panic!("{way}: {name}: {e}")),
                );
                assert!(root.join("real").join(name).is_file(), "{way}: {name}");
            }
        });
    }

    /// FAST: a name at a time, the files of one directory cost one walk to
    /// it, not one each — the parent is held for the run.
    #[test]
    fn the_files_of_one_directory_walk_to_it_once() {
        let (_dir, root, _outside) = tree();
        let within = Within::hold(&root);
        #[cfg(target_os = "linux")]
        super::NO_OPENAT2.with(|no| no.set(true));
        create_dirs_within(&root.join("a/b/c"), Some(&within)).unwrap();
        let before = resume::PARENT_WALKS.with(std::cell::Cell::get);
        for n in 0..50 {
            let at = root.join(format!("a/b/c/{n}.bin"));
            drop(create_regular_within(&at, Some(&within)).unwrap());
        }
        let walks = resume::PARENT_WALKS.with(std::cell::Cell::get) - before;
        #[cfg(target_os = "linux")]
        super::NO_OPENAT2.with(|no| no.set(false));
        assert!(walks <= 1, "{walks} walks for 50 files in one directory");
        assert_eq!(std::fs::read_dir(root.join("a/b/c")).unwrap().count(), 50);
    }

    /// The directories open beneath `root` now — strictly beneath it, so the
    /// root itself and what other tests hold are not counted (Linux:
    /// `/proc/self/fd`).
    #[cfg(target_os = "linux")]
    fn held_beneath(root: &Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter(|at| at.starts_with(root) && at != root)
            .count()
    }

    /// The parents held are bounded: a tree deeper and wider than the bound
    /// lands whole, and no more directories are held at once than it.
    #[test]
    fn a_tree_deeper_and_wider_than_the_bound_lands_whole() {
        const BOUND: usize = 4;
        each_way(|way| {
            let (_dir, root, _outside) = tree();
            let within = Within::hold(&root).with_parents_bound(BOUND);
            let mut most = 0;
            for top in 0..12 {
                let directory = root.join(format!("t{top}/one/two/three/four/five"));
                create_dirs_within(&directory, Some(&within)).unwrap();
                for n in 0..3 {
                    drop(
                        create_regular_within(&directory.join(format!("{n}.bin")), Some(&within))
                            .unwrap_or_else(|e| panic!("{way}: {e}")),
                    );
                    most = most.max(within.parents_held());
                    #[cfg(target_os = "linux")]
                    {
                        let open = held_beneath(&root);
                        assert!(open <= BOUND, "{way}: {open} directories held");
                    }
                }
            }
            assert!(most <= BOUND, "{way}: {most} held");
            for top in 0..12 {
                let directory = root.join(format!("t{top}/one/two/three/four/five"));
                assert_eq!(
                    std::fs::read_dir(&directory).unwrap().count(),
                    3,
                    "{way}: {top}"
                );
            }
            drop(within);
            #[cfg(target_os = "linux")]
            assert_eq!(held_beneath(&root), 0, "{way}: let go with the root");
        });
    }

    /// TREE_FIDELITY D12: a destination root reached within a module is held
    /// where it was judged — written beneath, though its path is exchanged
    /// for a link out since — and one not there yet beneath the deepest part
    /// that is; one that leads out of the module is refused.
    #[test]
    fn a_destination_reached_within_a_module_is_held_where_it_was_judged() {
        each_way(|way| {
            let (_dir, module, outside) = tree();
            std::fs::create_dir(module.join("d")).unwrap();
            let held = Within::reach_within(&module.join("d"), &module).unwrap();
            let missing = Within::reach_within(&module.join("d/new/deeper"), &module).unwrap();
            std::fs::rename(module.join("d"), module.join("d.saved")).unwrap();
            symlink(&outside, module.join("d")).unwrap();
            drop(create_regular_within(&module.join("d/f.bin"), Some(&held)).unwrap());
            create_dirs_within(&module.join("d/new/deeper"), Some(&missing)).unwrap();
            drop(
                create_regular_within(&module.join("d/new/deeper/g.bin"), Some(&missing)).unwrap(),
            );
            assert!(module.join("d.saved/f.bin").is_file(), "{way}");
            assert!(module.join("d.saved/new/deeper/g.bin").is_file(), "{way}");
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "{way}");
            let out = Within::reach_within(&module.join("d"), &module).unwrap_err();
            assert_eq!(out.kind(), std::io::ErrorKind::PermissionDenied, "{way}");
        });
    }

    /// A file made and then refused is removed by its name in the directory
    /// that holds it — reached beneath the root before the look — and only
    /// while it is the file made. The seam exchanges that directory for a
    /// link out of the destination, where a file of the same name stands,
    /// between the refusal and the removal: the file made is removed where
    /// it was made, and the one outside is untouched. By its path, the look
    /// went through the link, found another file, and left the one made.
    #[test]
    fn a_file_made_and_refused_is_removed_in_its_held_parent() {
        fn exchange(dst: &Path) {
            let d = dst.parent().unwrap();
            let root = d.parent().unwrap();
            std::fs::rename(d, root.join("d.saved")).unwrap();
            symlink(root.parent().unwrap().join("outside"), d).unwrap();
        }
        each_way(|way| {
            let (_dir, root, outside) = tree();
            std::fs::create_dir(root.join("d")).unwrap();
            std::fs::write(outside.join("f.bin"), b"theirs").unwrap();
            let within = Within::hold(&root);
            let at = root.join("d/f.bin");
            CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
            BEFORE_A_MADE_FILE_IS_REMOVED
                .lock()
                .unwrap()
                .push((at.clone(), exchange));
            let refused = create_regular_within(&at, Some(&within));
            CREATE_LOOK_FAULTS
                .lock()
                .unwrap()
                .retain(|fault| fault != &at);
            BEFORE_A_MADE_FILE_IS_REMOVED
                .lock()
                .unwrap()
                .retain(|(hooked, _)| hooked != &at);
            assert!(refused.is_err(), "{way}: its look refused");
            assert!(
                std::fs::symlink_metadata(root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{way}: the seam ran"
            );
            assert!(
                !root.join("d.saved/f.bin").exists(),
                "{way}: the file made is removed where it was made"
            );
            assert_eq!(
                std::fs::read(outside.join("f.bin")).unwrap(),
                b"theirs",
                "{way}: and nothing outside is touched"
            );
        });
    }

    /// …and only while it is the file made. Another file put at the name
    /// since — in the same directory, the one made gone — is somebody's, and
    /// stays. (tf-2g, found by the working agent's mutation: a removal, in
    /// the held parent, of whatever stood at the name passed every guard.)
    /// The other file is made beside the first and moved over it, so that
    /// the two are never one file number.
    #[test]
    fn a_file_put_where_the_made_one_stood_is_not_removed() {
        fn replace(dst: &Path) {
            let beside = dst.with_extension("theirs");
            std::fs::write(&beside, b"someone else's").unwrap();
            std::fs::rename(&beside, dst).unwrap();
        }
        each_way(|way| {
            let (_dir, root, _outside) = tree();
            std::fs::create_dir(root.join("d")).unwrap();
            let within = Within::hold(&root);
            let at = root.join("d/f.bin");
            CREATE_LOOK_FAULTS.lock().unwrap().push(at.clone());
            BEFORE_A_MADE_FILE_IS_REMOVED
                .lock()
                .unwrap()
                .push((at.clone(), replace));
            let refused = create_regular_within(&at, Some(&within));
            CREATE_LOOK_FAULTS
                .lock()
                .unwrap()
                .retain(|fault| fault != &at);
            BEFORE_A_MADE_FILE_IS_REMOVED
                .lock()
                .unwrap()
                .retain(|(hooked, _)| hooked != &at);
            assert!(refused.is_err(), "{way}: its look refused");
            assert_eq!(
                std::fs::read(&at).ok().as_deref(),
                Some(&b"someone else's"[..]),
                "{way}: a file put at the name since is not the one made, and stays"
            );
        });
    }
}

/// TREE_FIDELITY D9 (slice 3): the count of directories made by their
/// names ([`made_counted`]) — on Windows the only way a transfer makes them
/// beneath its root, and on Unix the way for a root nothing is held of and
/// for what lies above the root (a destination that is one file, its
/// directories not there yet). Ungated, so that it runs on every system.
#[cfg(test)]
mod made_counted_tests {
    use super::*;

    /// A directory made with the ones above it missing counts each once;
    /// one already there counts nothing, and so does a second call.
    #[test]
    fn a_directory_made_by_its_name_counts_each_it_made_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let within = Within::hold(root.clone());
        made_counted(&root.join("a").join("b").join("c"), &within).unwrap();
        assert_eq!(within.directories_made(), 3, "a, a/b and a/b/c");
        assert!(root.join("a").join("b").join("c").is_dir());
        made_counted(&root.join("a").join("b").join("c"), &within).unwrap();
        assert_eq!(within.directories_made(), 3, "a second call makes nothing");
        made_counted(&root.join("a").join("d"), &within).unwrap();
        assert_eq!(within.directories_made(), 4, "a/d alone: a was there");
        made_counted(&root, &within).unwrap();
        assert_eq!(within.directories_made(), 4, "the root was there");
    }

    /// The same through [`create_dirs_within`], where nothing of the root is
    /// held — its directories not there yet, as for a destination that is
    /// one file: what it makes is counted, the root among them, on every
    /// system.
    #[test]
    fn directories_made_where_the_root_is_not_there_yet_are_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("not-yet");
        let within = Within::hold(root.clone());
        create_dirs_within(&root.join("a").join("b"), Some(&within)).unwrap();
        assert!(root.join("a").join("b").is_dir());
        assert_eq!(within.directories_made(), 3, "the root, a and a/b");
        create_dirs_within(&root.join("a").join("b"), Some(&within)).unwrap();
        assert_eq!(within.directories_made(), 3, "a second call makes nothing");
    }
}
