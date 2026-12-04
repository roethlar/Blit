//! What a read-only walk reads, through what holds it (cr-uv9-1).
//!
//! `ls`, `du` and `find` read a tree. Read by its PATHS, each read is a new
//! look-up of every name from the top down: a directory replaced by a
//! link between two reads leads the next one wherever the link points — a
//! daemon's walk out of its module, past the check that let it start.
//!
//! On Unix a walk here HOLDS each directory it reads, open, and reads
//! what is in it through that: each entry looked up there, each directory
//! below entered there, never through a link. The start is reached the
//! same way — from the root the walk may not leave, one name at a time,
//! none of them a link; a link the start was typed to be read through is
//! resolved first, and its place must lie in the root. Anything replaced
//! by a link after that is an error, not a way out.
//!
//! Elsewhere the walk reads by path, as it always has.

use std::ffi::OsStr;
use std::path::Path;

use crate::listing::Kind;

/// What a look at one entry says: the entry itself, a link being a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Looked {
    pub kind: Kind,
    pub len: u64,
    /// When it was last written: nanoseconds since 1970, less than none
    /// before it.
    pub mtime_nanos: i128,
    /// The same, in whole seconds, as a header carries it.
    pub mtime_seconds: i64,
    /// The space allocated to it: 512-byte blocks on Unix; its length
    /// elsewhere, a directory counting nothing of its own.
    pub allocated: u64,
    /// Which file it is, and how many names it has, where the look says
    /// (Unix).
    pub identity: Option<(u64, u64)>,
    pub names: u64,
}

impl Looked {
    pub(crate) fn is_dir(&self) -> bool {
        self.kind == Kind::Directory
    }

    /// The look `metadata` is.
    #[cfg(not(unix))]
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            kind: Kind::of(metadata.file_type()),
            len: metadata.len(),
            mtime_nanos: metadata.modified().map_or(0, crate::find::nanos_of),
            mtime_seconds: crate::wire_metadata::mtime_seconds(metadata).unwrap_or(0),
            allocated: if metadata.is_dir() { 0 } else { metadata.len() },
            identity: None,
            names: 1,
        }
    }
}

#[cfg(unix)]
pub(crate) use imp::{directory_unlinked, search_in, stat_in, Stat, TO_SEARCH};
pub(crate) use imp::{Directory, Listed, Start};
#[cfg(all(test, unix))]
pub(crate) use imp::{LISTING_FAILS_IN, NO_KIND_LISTED};

/// An entry a directory lists: its name, and its kind where the listing
/// says (no look-up).
impl Listed {
    pub(crate) fn name(&self) -> &OsStr {
        self.name_of()
    }

    pub(crate) fn kind(&self) -> Option<Kind> {
        self.kind
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_ENTERING: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type BeforeEnteringUnder = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

/// Test seam: hooks run before a walk enters a directory beneath a path,
/// on whatever thread the walk runs (a transfer's scan runs on the
/// blocking pool), each keyed by a path the directory's starts with.
#[cfg(test)]
static BEFORE_ENTERING_UNDER: std::sync::Mutex<Vec<(std::path::PathBuf, BeforeEnteringUnder)>> =
    std::sync::Mutex::new(Vec::new());

/// LIST_JOBS "Running": the moment between a selection's look at a listed
/// folder and its hold on it — the seam a walk's entering has, for a test to
/// exchange the folder in.
#[cfg(unix)]
pub(crate) fn before_holding(path: &Path) {
    before_entering(path);
}

/// Test seam: the moment before a walk enters a directory, by the path it
/// would have by name — for a test to replace it. Production never sets
/// it.
fn before_entering(_path: &Path) {
    #[cfg(test)]
    {
        BEFORE_ENTERING.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(_path);
            }
        });
        let hooks: Vec<BeforeEnteringUnder> = BEFORE_ENTERING_UNDER
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _path.starts_with(under))
                    .map(|(_, hook)| std::sync::Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path);
        }
    }
}

#[cfg(all(test, unix))]
static AFTER_ENTERING_UNDER: std::sync::Mutex<Vec<(std::path::PathBuf, BeforeEnteringUnder)>> =
    std::sync::Mutex::new(Vec::new());

/// Test seam: the moment just after a walk's open of a directory to enter
/// it, whether it opened or not — for a test to exchange it back.
#[cfg(unix)]
fn after_entering(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeEnteringUnder> = AFTER_ENTERING_UNDER
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _path.starts_with(under))
                    .map(|(_, hook)| std::sync::Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path);
        }
    }
}

/// Run `hook` just after each open of a directory beneath `under` to enter
/// it, on any thread, while the guard lives.
#[cfg(all(test, unix))]
pub(crate) fn after_entering_under(
    under: &Path,
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> impl Drop {
    struct Cleared(std::path::PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = AFTER_ENTERING_UNDER.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    AFTER_ENTERING_UNDER
        .lock()
        .expect("entering seams")
        .push((under.to_path_buf(), std::sync::Arc::new(hook)));
    Cleared(under.to_path_buf())
}

/// Run `hook` before each directory beneath `under` is entered, on any
/// thread, while the guard lives.
#[cfg(all(test, unix))]
pub(crate) fn before_entering_under(
    under: &Path,
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> impl Drop {
    struct Cleared(std::path::PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = BEFORE_ENTERING_UNDER.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    BEFORE_ENTERING_UNDER
        .lock()
        .expect("entering seams")
        .push((under.to_path_buf(), std::sync::Arc::new(hook)));
    Cleared(under.to_path_buf())
}

/// Run `hook` at each [`before_entering`] on this thread while the guard
/// lives.
#[cfg(all(test, unix))]
pub(crate) fn before_each_entering(hook: impl FnMut(&Path) + 'static) -> impl Drop {
    struct Cleared;
    impl Drop for Cleared {
        fn drop(&mut self) {
            BEFORE_ENTERING.with(|hook| hook.borrow_mut().take());
        }
    }
    BEFORE_ENTERING.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    Cleared
}

/// Whether `start` was typed for the system to look through a link
/// standing at its last name: a separator, or a `.`, after it.
#[cfg(unix)]
fn typed_through(start: &Path) -> bool {
    let bytes = start.as_os_str().as_encoded_bytes();
    bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

#[cfg(unix)]
mod imp {
    use super::{after_entering, before_entering, typed_through, Kind, Looked};
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
    use std::path::{Component, Path, PathBuf};
    #[cfg(not(target_os = "linux"))]
    use std::ptr::NonNull;

    #[cfg(not(target_os = "linux"))]
    use libc::{fstat, fstatat, readdir, stat};
    #[cfg(target_os = "linux")]
    use libc::{fstat64 as fstat, fstatat64 as fstatat, stat64 as stat};

    /// What a look at an entry fills in, as the system gives it.
    pub(crate) type Stat = stat;

    /// How a directory on the way to a start is opened: to be searched and
    /// no more, where the system has such a way (as `rm`'s passages are).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) const TO_SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    pub(crate) const TO_SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    )))]
    pub(crate) const TO_SEARCH: libc::c_int = libc::O_RDONLY;

    const TO_LIST: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

    fn c_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    }

    /// The refusal of a start, or anything it leads to, that lies out of
    /// the root it is read in — told by its type
    /// ([`crate::path_safety::LeadsOutOfTheRoot`]), in this walk's own words.
    fn leaves_the_root() -> io::Error {
        crate::path_safety::LeadsOutOfTheRoot::error(
            io::ErrorKind::PermissionDenied,
            "it leads out of the directory it is read in",
        )
    }

    /// TREE_FIDELITY D12 (slice 2): an error of the walk a start is reached
    /// by beneath the root held: a way out of it, told by its type, is this
    /// walk's refusal ([`leaves_the_root`]); anything else, as it is.
    fn the_walks(error: io::Error) -> io::Error {
        if crate::path_safety::leads_out_of_the_root(&error) {
            leaves_the_root()
        } else {
            error
        }
    }

    fn kind_of_mode(mode: libc::mode_t) -> Kind {
        match mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Directory,
            libc::S_IFLNK => Kind::Link,
            libc::S_IFIFO => Kind::Fifo,
            libc::S_IFSOCK => Kind::Socket,
            libc::S_IFCHR => Kind::CharDevice,
            libc::S_IFBLK => Kind::BlockDevice,
            _ => Kind::Other,
        }
    }

    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    fn looked(found: &stat) -> Looked {
        let seconds = found.st_mtime as i64;
        Looked {
            kind: kind_of_mode(found.st_mode as libc::mode_t),
            len: found.st_size as u64,
            mtime_nanos: i128::from(seconds) * 1_000_000_000
                + i128::from(found.st_mtime_nsec as i64),
            mtime_seconds: seconds,
            allocated: (found.st_blocks as u64).saturating_mul(512),
            identity: Some((found.st_dev as u64, found.st_ino as u64)),
            names: found.st_nlink as u64,
        }
    }

    /// The entry called `name` in the directory `fd` holds — itself, or
    /// with `follow`, what a link there points to.
    fn look_at(fd: RawFd, name: &CStr, follow: bool) -> io::Result<Looked> {
        stat_at(fd, name, follow).map(|found| looked(&found))
    }

    /// [`look_at`], as the system fills it in.
    fn stat_at(fd: RawFd, name: &CStr, follow: bool) -> io::Result<stat> {
        let mut found = std::mem::MaybeUninit::<stat>::uninit();
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        // SAFETY: `fd` is open for the length of the call, `name` is a
        // NUL-terminated string that outlives it, and `found` is a
        // writable record the call fills on success.
        if unsafe { fstatat(fd, name.as_ptr(), found.as_mut_ptr(), flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so the record is filled in.
        Ok(unsafe { found.assume_init() })
    }

    /// The entry at `path` itself, by its path: a root a walk is given, or
    /// a start with no last name — never one read in a root.
    fn look_path(path: &Path) -> io::Result<Looked> {
        look_at(libc::AT_FDCWD, &c_name(path.as_os_str())?, false)
    }

    fn look_held(fd: RawFd) -> io::Result<Looked> {
        let mut found = std::mem::MaybeUninit::<stat>::uninit();
        // SAFETY: as in `look_at`.
        if unsafe { fstat(fd, found.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded.
        Ok(looked(&unsafe { found.assume_init() }))
    }

    fn opened(fd: RawFd) -> io::Result<OwnedFd> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is an open descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_path(path: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        let path = c_name(path.as_os_str())?;
        // SAFETY: `path` is NUL-terminated and outlives the call.
        opened(unsafe { libc::open(path.as_ptr(), flags) })
    }

    fn open_at(fd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: `fd` is open for the length of the call and `name` is a
        // NUL-terminated string that outlives it.
        opened(unsafe { libc::openat(fd, name.as_ptr(), flags) })
    }

    fn read_link_at(fd: RawFd, name: &CStr) -> io::Result<PathBuf> {
        let mut buffer = vec![0u8; 256];
        loop {
            // SAFETY: `buffer` is writable for its length; the call
            // writes at most that many bytes.
            let read = unsafe {
                libc::readlinkat(fd, name.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len())
            };
            if read < 0 {
                return Err(io::Error::last_os_error());
            }
            let read = read as usize;
            if read < buffer.len() {
                buffer.truncate(read);
                return Ok(PathBuf::from(OsString::from_vec(buffer)));
            }
            buffer.resize(buffer.len() * 2, 0);
        }
    }

    /// TREE_FIDELITY D10 (slice 2): what the entry called `name` in the
    /// directory `at` holds is — itself, a link being a link.
    pub(crate) fn stat_in(at: RawFd, name: &OsStr) -> io::Result<Stat> {
        stat_at(at, &c_name(name)?, false)
    }

    /// TREE_FIDELITY D2 (slice 2): the directory called `name` in the
    /// directory `at` holds — never through a link standing at that name —
    /// opened to be searched and no more: a step on a walk's way back down.
    pub(crate) fn search_in(at: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
        open_at(
            at,
            &c_name(name)?,
            TO_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    }

    /// The directory a CANONICAL path names — one with no link in it,
    /// lying in `root` — reached from `root` down, one name at a time,
    /// each in the one before and never through a link; searched, and
    /// opened to be listed with `to_list`. With no root, opened by its
    /// path.
    /// cr-uv10-1: the directory at an ABSOLUTE path with no link in it — the
    /// root a walk is given, resolved when it was configured — opened from
    /// `/` one name at a time, never through a link. A folder above it
    /// replaced by a link would have led the open, by the path, wherever
    /// the link points; here it is an error. A relative path is opened by
    /// its path.
    fn open_unlinked(path: &Path, last_flags: libc::c_int) -> io::Result<OwnedFd> {
        if !path.is_absolute() {
            return open_path(path, last_flags);
        }
        let names: Vec<&OsStr> = path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(Ok(name)),
                Component::RootDir => None,
                _ => Some(Err(io::Error::from(io::ErrorKind::InvalidInput))),
            })
            .collect::<io::Result<_>>()?;
        if names.is_empty() {
            return open_path(path, last_flags);
        }
        let mut held = open_path(
            Path::new("/"),
            TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )?;
        for (index, name) in names.iter().enumerate() {
            let flags = if index + 1 == names.len() {
                last_flags
            } else {
                TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC
            };
            held = open_at(held.as_raw_fd(), &c_name(name)?, flags | libc::O_NOFOLLOW)?;
        }
        Ok(held)
    }

    /// cr-ecm23-3: the directory at an absolute path with no link in it,
    /// held — opened from `/` one name at a time, never through a link —
    /// for a file to be made and named in it. cr-ecm24-7: held to be
    /// searched, as the passages on the way are: making and naming a file
    /// in it asks only that it be written and searched. Held to be read, a
    /// directory that could not be listed (0300) was refused.
    pub(crate) fn directory_unlinked(path: &Path) -> io::Result<OwnedFd> {
        open_unlinked(path, TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC)
    }

    /// cr-uv10-1: the entry at an absolute path with no link in it, itself:
    /// looked up in its directory, opened by [`open_unlinked`].
    fn look_unlinked(path: &Path) -> io::Result<Looked> {
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if path.is_absolute() => {
                let held = open_unlinked(parent, TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
                look_at(held.as_raw_fd(), &c_name(name)?, false)
            }
            _ => look_path(path),
        }
    }

    fn open_canonical(canonical: &Path, root: Option<&Path>, to_list: bool) -> io::Result<OwnedFd> {
        let last_flags = if to_list {
            TO_LIST
        } else {
            TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC
        };
        let Some(root) = root else {
            before_entering(canonical);
            return open_path(canonical, last_flags);
        };
        let below = canonical
            .strip_prefix(root)
            .map_err(|_| leaves_the_root())?;
        let names: Vec<&OsStr> = below
            .components()
            .map(|component| match component {
                Component::Normal(name) => Ok(name),
                _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
            })
            .collect::<io::Result<_>>()?;
        if names.is_empty() {
            before_entering(root);
            return open_unlinked(root, last_flags);
        }
        let mut held = open_unlinked(root, TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
        let mut at = root.to_path_buf();
        for (index, name) in names.iter().enumerate() {
            at.push(name);
            let flags = if index + 1 == names.len() {
                last_flags
            } else {
                TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC
            };
            before_entering(&at);
            held = open_at(held.as_raw_fd(), &c_name(name)?, flags | libc::O_NOFOLLOW)?;
        }
        Ok(held)
    }

    /// One directory a walk reads: listed, looked into, and entered
    /// through what holds it.
    pub(crate) struct Directory {
        /// The listing stream; it owns the descriptor.
        stream: Stream,
        ended: bool,
        /// Its path, by its names — said of it, and never opened.
        path: PathBuf,
        /// It is the root a walk may not leave: its `..` is itself.
        is_root: bool,
    }

    /// A directory's listing as the system gives it: on Linux read straight
    /// from the descriptor (`getdents64`, as the C library's own listing
    /// reads it, with a buffer of the same size) — so a directory costs its
    /// open, its reads and its close, as one opened by its path does; the
    /// C library's way from a descriptor (`fdopendir`) asks two questions
    /// more of each. Elsewhere, that way (`fdopendir`, `readdir`).
    #[cfg(target_os = "linux")]
    struct Stream {
        fd: OwnedFd,
        buffer: Box<[u8]>,
        at: usize,
        filled: usize,
    }

    #[cfg(target_os = "linux")]
    impl Stream {
        /// The C library's listing buffer (`__alloc_dir`): 32 KiB.
        const BUFFER: usize = 32 * 1024;

        /// The buffer is made at the first read: a directory held only to
        /// be looked into and entered (reached again by a walk) has none.
        fn of(fd: OwnedFd) -> io::Result<Self> {
            Ok(Self {
                fd,
                buffer: Box::default(),
                at: 0,
                filled: 0,
            })
        }

        fn fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }

        /// The next name and its listed type; `None` at the end.
        fn next(&mut self) -> Option<io::Result<(CString, u8)>> {
            const RECLEN: usize = std::mem::offset_of!(libc::dirent64, d_reclen);
            const TYPE: usize = std::mem::offset_of!(libc::dirent64, d_type);
            const NAME: usize = std::mem::offset_of!(libc::dirent64, d_name);
            if self.at >= self.filled {
                if self.buffer.is_empty() {
                    self.buffer = vec![0u8; Self::BUFFER].into_boxed_slice();
                }
                // SAFETY: the descriptor is open; the buffer is writable
                // for its whole length, and the call writes no more.
                let read = unsafe {
                    libc::syscall(
                        libc::SYS_getdents64,
                        self.fd.as_raw_fd(),
                        self.buffer.as_mut_ptr(),
                        self.buffer.len(),
                    )
                };
                if read < 0 {
                    return Some(Err(io::Error::last_os_error()));
                }
                if read == 0 {
                    return None;
                }
                self.at = 0;
                self.filled = read as usize;
            }
            let record = &self.buffer[self.at..self.filled];
            let length = record
                .get(RECLEN..RECLEN + 2)
                .map(|bytes| usize::from(u16::from_ne_bytes([bytes[0], bytes[1]])))
                .filter(|length| *length > NAME && *length <= record.len());
            let Some(length) = length else {
                self.at = self.filled;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a directory listing record that does not fit",
                )));
            };
            let kind = record[TYPE];
            let name = &record[NAME..length];
            let name = &name[..name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len())];
            self.at += length;
            Some(Ok((
                CString::new(name).expect("a listed name ends at its first NUL"),
                kind,
            )))
        }
    }

    #[cfg(not(target_os = "linux"))]
    struct Stream(NonNull<libc::DIR>);

    #[cfg(not(target_os = "linux"))]
    impl Stream {
        fn of(fd: OwnedFd) -> io::Result<Self> {
            let raw = std::os::unix::io::IntoRawFd::into_raw_fd(fd);
            // SAFETY: `raw` is an open directory descriptor this function
            // owns; on success the stream owns it, on failure it is closed.
            match NonNull::new(unsafe { libc::fdopendir(raw) }) {
                Some(stream) => Ok(Self(stream)),
                None => {
                    let error = io::Error::last_os_error();
                    // SAFETY: still this function's descriptor.
                    unsafe { libc::close(raw) };
                    Err(error)
                }
            }
        }

        fn fd(&self) -> RawFd {
            // SAFETY: the stream is open until this value is dropped.
            unsafe { libc::dirfd(self.0.as_ptr()) }
        }

        /// The next name and its listed type; `None` at the end.
        fn next(&mut self) -> Option<io::Result<(CString, u8)>> {
            // SAFETY: setting this thread's errno, read just below to
            // tell the end of the listing from a failure.
            unsafe { *errno_location() = 0 };
            // SAFETY: the stream is open and only this call reads it.
            let entry = unsafe { readdir(self.0.as_ptr()) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                return match error.raw_os_error() {
                    Some(code) if code != 0 => Some(Err(error)),
                    _ => None,
                };
            }
            // SAFETY: a non-null entry is valid until the next read of
            // this stream; its name is NUL-terminated within it, and
            // is copied before that read.
            Some(Ok(unsafe {
                (
                    CStr::from_ptr(std::ptr::addr_of!((*entry).d_name).cast()).to_owned(),
                    (*entry).d_type,
                )
            }))
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: the stream is open and is not used after this.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    impl Directory {
        fn listing(fd: OwnedFd, path: PathBuf, is_root: bool) -> io::Result<Self> {
            Ok(Self {
                stream: Stream::of(fd)?,
                ended: false,
                path,
                is_root,
            })
        }

        /// TREE_FIDELITY D2 (slice 2): the directory a walk's root holds
        /// — `held`, open to be searched — opened to be listed, for the
        /// walk below it; `path` is how it is named.
        pub(crate) fn of_held_root(held: RawFd, path: PathBuf) -> io::Result<Self> {
            let fd = open_at(held, c".", TO_LIST)?;
            Directory::listing(fd, path, false)
        }

        /// TREE_FIDELITY D2 (slice 2): the directory called `name` in the
        /// directory `at` holds — never through a link standing at that
        /// name — opened to be listed. `path` is how it is named.
        pub(crate) fn named_in(at: RawFd, name: &OsStr, path: PathBuf) -> io::Result<Self> {
            before_entering(&path);
            let fd = open_at(at, &c_name(name)?, TO_LIST | libc::O_NOFOLLOW);
            after_entering(&path);
            Directory::listing(fd?, path, false)
        }

        /// The descriptor that holds it, to open what is in it.
        pub(crate) fn raw_fd(&self) -> RawFd {
            self.fd()
        }

        fn fd(&self) -> RawFd {
            self.stream.fd()
        }

        /// Its next entry, `.` and `..` passed over. After the end, or an
        /// error — given once — nothing more.
        pub(crate) fn next_entry(&mut self) -> Option<io::Result<Listed>> {
            loop {
                if self.ended {
                    return None;
                }
                #[cfg(test)]
                if LISTING_FAILS_IN.with(|failing| failing.borrow().as_deref() == Some(&self.path))
                {
                    self.ended = true;
                    return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
                }
                let (name, kind) = match self.stream.next() {
                    Some(Ok(listed)) => listed,
                    Some(Err(error)) => {
                        self.ended = true;
                        return Some(Err(error));
                    }
                    None => {
                        self.ended = true;
                        return None;
                    }
                };
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                #[cfg(test)]
                let kind = if NO_KIND_LISTED.with(std::cell::Cell::get) {
                    libc::DT_UNKNOWN
                } else {
                    kind
                };
                let kind = match kind {
                    libc::DT_REG => Some(Kind::File),
                    libc::DT_DIR => Some(Kind::Directory),
                    libc::DT_LNK => Some(Kind::Link),
                    libc::DT_FIFO => Some(Kind::Fifo),
                    libc::DT_SOCK => Some(Kind::Socket),
                    libc::DT_CHR => Some(Kind::CharDevice),
                    libc::DT_BLK => Some(Kind::BlockDevice),
                    libc::DT_UNKNOWN => None,
                    _ => Some(Kind::Other),
                };
                return Some(Ok(Listed { kind, c_name: name }));
            }
        }

        /// What `listed` is — the entry itself, a link being a link.
        pub(crate) fn look(&self, listed: &Listed) -> io::Result<Looked> {
            look_at(self.fd(), &listed.c_name, false)
        }

        /// [`Self::look`], as the system fills it in.
        pub(crate) fn stat(&self, listed: &Listed) -> io::Result<Stat> {
            stat_at(self.fd(), &listed.c_name, false)
        }

        /// The entry `listed` opened HERE with `flags`, never through a link
        /// standing at its name (`O_NOFOLLOW`).
        pub(crate) fn open_entry(
            &self,
            listed: &Listed,
            flags: libc::c_int,
        ) -> io::Result<OwnedFd> {
            open_at(
                self.fd(),
                &listed.c_name,
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        }

        /// The directory `listed` is, entered HERE, never through a link
        /// standing in its place.
        pub(crate) fn enter(&self, listed: &Listed) -> io::Result<Directory> {
            self.enter_as(listed, self.path.join(listed.name_of()))
        }

        /// [`Self::enter`], the directory entered named `path`.
        pub(crate) fn enter_as(&self, listed: &Listed, path: PathBuf) -> io::Result<Directory> {
            before_entering(&path);
            let fd = open_at(self.fd(), &listed.c_name, TO_LIST | libc::O_NOFOLLOW);
            after_entering(&path);
            Directory::listing(fd?, path, false)
        }

        /// Where the link `listed` points, as it holds it.
        pub(crate) fn link_target(&self, listed: &Listed) -> io::Result<PathBuf> {
            read_link_at(self.fd(), &listed.c_name)
        }

        /// The identity of a file of several names: what the look says.
        pub(crate) fn several_names(
            &self,
            _listed: &Listed,
            looked: &Looked,
        ) -> Option<(u64, u64)> {
            several(looked)
        }

        /// This directory itself.
        pub(crate) fn itself(&self) -> io::Result<Looked> {
            look_held(self.fd())
        }

        /// The directory above it — itself, for the root a walk may not
        /// leave.
        pub(crate) fn above(&self) -> io::Result<Looked> {
            if self.is_root {
                return self.itself();
            }
            look_at(self.fd(), c"..", true)
        }
    }

    fn several(looked: &Looked) -> Option<(u64, u64)> {
        (!looked.is_dir() && looked.names > 1)
            .then_some(looked.identity)
            .flatten()
    }

    #[cfg(target_os = "android")]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__errno_location()
    }
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__error()
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    )))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__errno()
    }

    #[cfg(test)]
    thread_local! {
        /// Test seam: this thread's listings say no entry's kind, as a
        /// filesystem that keeps none does (`DT_UNKNOWN`).
        pub(crate) static NO_KIND_LISTED: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Test seam: on this thread, the listing of the directory named
        /// this fails, as a read the system refuses partway.
        pub(crate) static LISTING_FAILS_IN: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    /// An entry a directory listed: its name, as the system holds it.
    pub(crate) struct Listed {
        pub(super) kind: Option<Kind>,
        c_name: CString,
    }

    impl Listed {
        pub(super) fn name_of(&self) -> &OsStr {
            OsStr::from_bytes(self.c_name.to_bytes())
        }
    }

    /// Where a start's own entry is.
    enum Place {
        /// In this directory, held to be searched, by this name.
        In(std::sync::Arc<OwnedFd>, CString),
        /// A directory read whole — the root, or a path with no last name
        /// (`/`, `.`): its canonical path.
        Whole(PathBuf),
    }

    /// A walk's start, as typed.
    pub(crate) struct Start {
        /// Its names alone: no separator or `.` after it.
        named: PathBuf,
        /// Typed for the system to look through a link at its last name.
        through: bool,
        root: Option<PathBuf>,
        place: Place,
        /// TREE_FIDELITY D12 (slice 2): with a root, the root held — opened
        /// from `/` one name at a time, never through a link — that the
        /// start is reached beneath, by one walk that judges each name as it
        /// reaches it; nothing for the root itself read as typed (a module
        /// may be one file), and without a root.
        within: Option<crate::copy::Within>,
        /// Where the start leads, every link followed beneath the root held
        /// ([`crate::copy::lead_beneath`]): reached once, the first time it
        /// is asked, and that place read from then on.
        led: std::cell::OnceCell<crate::copy::Led>,
    }

    impl Start {
        /// `start` as typed, read in `root` and never out of it — the
        /// directory its entry is in held, reached from `root` one name at
        /// a time. An error is the start's own: it cannot be looked up.
        ///
        /// TREE_FIDELITY D12 (slice 2): with a root, the start is RESOLVED
        /// beneath the root held — by the copy's walk, held to the
        /// listing's own rule for links ([`crate::copy::lead_beneath`]):
        /// every link on the way followed there and never out of it, the
        /// start's own last name not — so no path is judged that is not
        /// the place then read. The start's directory was found by its path
        /// (`canonicalize`) and that path then reached from the root a name
        /// at a time: an exchange in between was an error; a start read
        /// through a link was found by its path again each time it was
        /// looked at or entered, and what stood there then was read.
        pub(crate) fn at(start: &Path, root: Option<&Path>) -> io::Result<Self> {
            let named: PathBuf = start.components().collect();
            let through = typed_through(start);
            let within = match root {
                Some(root) if named != root || through => Some(crate::copy::Within::held(
                    root,
                    open_unlinked(root, TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC)?,
                )),
                _ => None,
            };
            // Where it lies is judged by the one way in: from the root
            // down, a path that is not below it is refused.
            let place = match (named.parent(), named.file_name()) {
                _ if root.is_some_and(|root| named == root) => {
                    Place::Whole(root.expect("checked").to_path_buf())
                }
                (Some(parent), Some(name)) => match &within {
                    Some(within) => match crate::copy::lead_beneath(within, &named, false)
                        .unwrap_or_else(|| Err(leaves_the_root()))
                        .map_err(the_walks)?
                    {
                        crate::copy::Led::Entry { directory, name } => Place::In(directory, name),
                        // A last name that is a name is had by it.
                        crate::copy::Led::Directory { .. } => {
                            return Err(io::Error::from(io::ErrorKind::InvalidInput))
                        }
                    },
                    None => {
                        let parent = if parent.as_os_str().is_empty() {
                            Path::new(".")
                        } else {
                            parent
                        };
                        let canonical = std::fs::canonicalize(parent)?;
                        Place::In(
                            std::sync::Arc::new(open_canonical(&canonical, root, false)?),
                            c_name(name)?,
                        )
                    }
                },
                _ => Place::Whole(std::fs::canonicalize(&named)?),
            };
            Ok(Self {
                named,
                through,
                root: root.map(Path::to_path_buf),
                place,
                within,
                led: std::cell::OnceCell::new(),
            })
        }

        /// Where the start leads beneath the root held — reached the first
        /// time it is asked, and that place from then on.
        fn led(&self, within: &crate::copy::Within) -> io::Result<&crate::copy::Led> {
            if let Some(led) = self.led.get() {
                return Ok(led);
            }
            let led = crate::copy::lead_beneath(within, &self.named, true)
                .unwrap_or_else(|| Err(leaves_the_root()))
                .map_err(the_walks)?;
            Ok(self.led.get_or_init(|| led))
        }

        /// Where what the start names lies, through every link — judged
        /// in the root by what then opens it ([`open_canonical`]).
        fn canonical(&self) -> io::Result<PathBuf> {
            std::fs::canonicalize(&self.named)
        }

        /// A directory read whole (`Place::Whole`), itself: the root by its
        /// path — a module may be one file — and anything else from the
        /// root down.
        fn look_whole(&self, path: &Path) -> io::Result<Looked> {
            match self.root.as_deref() {
                Some(root) if path != root => {
                    look_held(open_canonical(path, Some(root), false)?.as_raw_fd())
                }
                // cr-uv10-1: the root itself, never through a link above it.
                Some(_) => look_unlinked(path),
                None => look_path(path),
            }
        }

        /// The start as typed: its own entry — or, typed with a separator
        /// after it, the directory a link there leads to (what is no
        /// directory is `Not a directory`).
        pub(crate) fn look(&self) -> io::Result<Looked> {
            if self.through {
                if let Some(within) = &self.within {
                    return match self.led(within)? {
                        crate::copy::Led::Directory { directory, .. } => {
                            look_held(directory.as_raw_fd())
                        }
                        crate::copy::Led::Entry { directory, name } => {
                            let looked = look_at(directory.as_raw_fd(), name, false)?;
                            if looked.is_dir() {
                                Ok(looked)
                            } else {
                                Err(io::Error::from_raw_os_error(libc::ENOTDIR))
                            }
                        }
                    };
                }
                let held = open_canonical(&self.canonical()?, self.root.as_deref(), false)?;
                return look_held(held.as_raw_fd());
            }
            match &self.place {
                Place::In(dir, name) => look_at(dir.as_raw_fd(), name, false),
                Place::Whole(path) => self.look_whole(path),
            }
        }

        /// What a link at the start leads to.
        pub(crate) fn look_through(&self) -> io::Result<Looked> {
            if let Some(within) = &self.within {
                return match self.led(within)? {
                    crate::copy::Led::Directory { directory, .. } => {
                        look_held(directory.as_raw_fd())
                    }
                    crate::copy::Led::Entry { directory, name } => {
                        look_at(directory.as_raw_fd(), name, false)
                    }
                };
            }
            let canonical = self.canonical()?;
            if self.root.as_deref() == Some(canonical.as_path()) {
                return self.look_whole(&canonical);
            }
            match (canonical.parent(), canonical.file_name()) {
                (Some(parent), Some(name)) => {
                    let held = open_canonical(parent, self.root.as_deref(), false)?;
                    look_at(held.as_raw_fd(), &c_name(name)?, false)
                }
                _ => self.look_whole(&canonical),
            }
        }

        /// The start, read as a directory as typed.
        pub(crate) fn enter(&self) -> io::Result<Directory> {
            match (&self.place, self.through) {
                (Place::In(dir, name), false) => {
                    before_entering(&self.named);
                    let fd = open_at(dir.as_raw_fd(), name, TO_LIST | libc::O_NOFOLLOW)?;
                    Directory::listing(fd, self.named.clone(), false)
                }
                _ => self.enter_through(),
            }
        }

        /// The directory a link at the start leads to.
        pub(crate) fn enter_through(&self) -> io::Result<Directory> {
            if let Some(within) = &self.within {
                let led = self.led(within)?;
                before_entering(&self.named);
                let (fd, is_root) = match led {
                    crate::copy::Led::Directory { directory, is_root } => {
                        (open_at(directory.as_raw_fd(), c".", TO_LIST)?, *is_root)
                    }
                    crate::copy::Led::Entry { directory, name } => (
                        open_at(directory.as_raw_fd(), name, TO_LIST | libc::O_NOFOLLOW)?,
                        false,
                    ),
                };
                return Directory::listing(fd, self.named.clone(), is_root);
            }
            let canonical = match &self.place {
                Place::Whole(path) if !self.through => path.clone(),
                _ => self.canonical()?,
            };
            let is_root = self.root.as_deref() == Some(canonical.as_path());
            let fd = open_canonical(&canonical, self.root.as_deref(), true)?;
            Directory::listing(fd, self.named.clone(), is_root)
        }

        /// Where a link at the start points, as it holds it.
        pub(crate) fn link_target(&self) -> io::Result<PathBuf> {
            match &self.place {
                Place::In(dir, name) => read_link_at(dir.as_raw_fd(), name),
                Place::Whole(path) => std::fs::read_link(path),
            }
        }

        /// TREE_FIDELITY D12 (`tf-5h`): the directory that answers for the
        /// filesystem of what the start leads to (`df`) — every link on the
        /// way and at its last name followed beneath the root held, never
        /// out of it: that place itself where it is a directory, else the
        /// directory that holds it, once it is seen to be there. Held to be
        /// searched and no more; never a path looked up again. Without a
        /// root held — none, or the root itself — the root, a name at a time
        /// from `/` and never through a link.
        pub(crate) fn measured(&self) -> io::Result<OwnedFd> {
            // What is no directory is answered for by the one that holds it
            // — the same filesystem but where it is itself a mount — once it
            // is seen to be there; typed as a directory, it is none.
            let holding = |dir: &OwnedFd, name: &CStr| -> io::Result<OwnedFd> {
                let looked = look_at(dir.as_raw_fd(), name, false)?;
                if self.through && !looked.is_dir() {
                    return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
                }
                dir.try_clone()
            };
            if let Some(within) = &self.within {
                return match self.led(within)? {
                    crate::copy::Led::Directory { directory, .. } => directory.try_clone(),
                    crate::copy::Led::Entry { directory, name } => holding(directory, name),
                };
            }
            match &self.place {
                Place::In(dir, name) => holding(dir, name),
                Place::Whole(path) => match directory_unlinked(path) {
                    // A module that is one file.
                    Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                        match (path.parent(), path.file_name()) {
                            (Some(parent), Some(name)) => {
                                holding(&directory_unlinked(parent)?, &c_name(name)?)
                            }
                            _ => Err(error),
                        }
                    }
                    held => held,
                },
            }
        }

        /// The identity of a start that is a file of several names.
        pub(crate) fn several_names(&self, looked: &Looked) -> Option<(u64, u64)> {
            several(looked)
        }

        /// cr-uv10-2: where the start's own entry is — the directory it is
        /// in, held, and which file `looked` says it is; nothing for a
        /// start read whole.
        pub(crate) fn seen(&self, looked: &Looked) -> Option<((u64, u64), (u64, u64))> {
            match &self.place {
                Place::In(dir, _) => look_held(dir.as_raw_fd())
                    .ok()
                    .and_then(|within| within.identity)
                    .zip(looked.identity),
                Place::Whole(_) => None,
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{Kind, Looked};
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    /// One directory a walk reads, by its path.
    pub(crate) struct Directory {
        path: PathBuf,
        entries: fs::ReadDir,
        root: Option<PathBuf>,
    }

    /// An entry a directory listed.
    pub(crate) struct Listed {
        pub(super) name: OsString,
        pub(super) kind: Option<Kind>,
        entry: fs::DirEntry,
    }

    impl Listed {
        pub(super) fn name_of(&self) -> &std::ffi::OsStr {
            &self.name
        }
    }

    impl Directory {
        fn read(path: &Path, root: Option<&Path>) -> io::Result<Self> {
            super::before_entering(path);
            Ok(Self {
                path: path.to_path_buf(),
                entries: fs::read_dir(path)?,
                root: root.map(Path::to_path_buf),
            })
        }

        pub(crate) fn next_entry(&mut self) -> Option<io::Result<Listed>> {
            let entry = match self.entries.next()? {
                Ok(entry) => entry,
                Err(error) => return Some(Err(error)),
            };
            let kind = entry.file_type().ok().map(Kind::of);
            Some(Ok(Listed {
                name: entry.file_name(),
                kind,
                entry,
            }))
        }

        pub(crate) fn look(&self, listed: &Listed) -> io::Result<Looked> {
            listed
                .entry
                .metadata()
                .map(|metadata| Looked::of(&metadata))
        }

        pub(crate) fn enter(&self, listed: &Listed) -> io::Result<Directory> {
            Self::read(&listed.entry.path(), self.root.as_deref())
        }

        pub(crate) fn link_target(&self, listed: &Listed) -> io::Result<PathBuf> {
            fs::read_link(listed.entry.path())
        }

        pub(crate) fn several_names(&self, listed: &Listed, looked: &Looked) -> Option<(u64, u64)> {
            several_names_at(&listed.entry.path(), looked)
        }

        pub(crate) fn itself(&self) -> io::Result<Looked> {
            fs::metadata(&self.path).map(|metadata| Looked::of(&metadata))
        }

        /// The directory above this one. Above the root — the whole of what
        /// the asker may see — there is nothing: its `..` is itself.
        pub(crate) fn above(&self) -> io::Result<Looked> {
            let canonical = fs::canonicalize(&self.path)?;
            let above = if self.root.as_deref() == Some(canonical.as_path()) {
                canonical
            } else {
                match canonical.parent() {
                    Some(parent) => parent.to_path_buf(),
                    None => canonical,
                }
            };
            fs::metadata(above).map(|metadata| Looked::of(&metadata))
        }
    }

    fn several_names_at(path: &Path, looked: &Looked) -> Option<(u64, u64)> {
        if looked.is_dir() {
            return None;
        }
        // The directory listing does not say how many names a file has;
        // the file has to be opened to learn it (and its identity).
        let (identity, names) = crate::transfers::filter::entry_identity(path)?;
        (names > 1).then_some(identity)
    }

    /// A walk's start, by its path as typed.
    pub(crate) struct Start {
        typed: PathBuf,
        root: Option<PathBuf>,
    }

    impl Start {
        pub(crate) fn at(start: &Path, root: Option<&Path>) -> io::Result<Self> {
            Ok(Self {
                typed: start.to_path_buf(),
                root: root.map(Path::to_path_buf),
            })
        }

        pub(crate) fn look(&self) -> io::Result<Looked> {
            fs::symlink_metadata(&self.typed).map(|metadata| Looked::of(&metadata))
        }

        pub(crate) fn look_through(&self) -> io::Result<Looked> {
            fs::metadata(&self.typed).map(|metadata| Looked::of(&metadata))
        }

        pub(crate) fn enter(&self) -> io::Result<Directory> {
            Directory::read(&self.typed, self.root.as_deref())
        }

        pub(crate) fn enter_through(&self) -> io::Result<Directory> {
            Directory::read(&self.typed, self.root.as_deref())
        }

        pub(crate) fn link_target(&self) -> io::Result<PathBuf> {
            fs::read_link(&self.typed)
        }

        pub(crate) fn several_names(&self, looked: &Looked) -> Option<(u64, u64)> {
            several_names_at(&self.typed, looked)
        }

        pub(crate) fn seen(&self, _looked: &Looked) -> Option<((u64, u64), (u64, u64))> {
            None
        }
    }
}

#[cfg(all(test, unix))]
mod start_tests {
    //! TREE_FIDELITY D12 (slice 2): a start read in a root is reached beneath
    //! the root held, by the copy's walk — each way a place is reached, by
    //! the kernel's walk and a name at a time.
    use super::Start;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn names_in(mut directory: super::Directory) -> Vec<String> {
        let mut names = Vec::new();
        while let Some(entry) = directory.next_entry() {
            names.push(
                entry
                    .expect("an entry")
                    .name()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        names.sort();
        names
    }

    /// A module `top/module` with `real/inside`, `link -> real`, and a tree
    /// outside it, `top/outside/leaked`.
    fn module() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().expect("canonical tempdir");
        let (root, outside) = (top.join("module"), top.join("outside"));
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("real/inside"), b"").unwrap();
        fs::write(outside.join("leaked"), b"").unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        (tmp, root, outside)
    }

    /// A start read through a link — typed `link/`, or named plainly and
    /// followed (`ls link`, `find -H link`) — is reached ONCE beneath the
    /// root held, and that place is what is read: what the link points to
    /// exchanged, once the start was looked at, for another directory or
    /// for a link out of the root, the directory looked at is the one
    /// listed, and nothing outside is read. Found by its path again to be
    /// entered, the other directory was listed — and the link out refused.
    #[test]
    fn a_start_read_through_a_link_lists_the_place_it_was_reached_at() {
        for &(way, off) in crate::copy::EACH_WAY {
            for (typed, a_link) in [
                ("link/", false),
                ("link/", true),
                ("link", false),
                ("link", true),
            ] {
                let case = format!("{way}, {typed}, a link {a_link}");
                let (_tmp, root, outside) = module();
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let start = Start::at(&root.join(typed), Some(&root)).expect("reached");
                let through = !typed.ends_with('/');
                let looked = if through {
                    assert_eq!(
                        start.look().expect("looked at").kind,
                        crate::listing::Kind::Link
                    );
                    start.look_through().expect("followed")
                } else {
                    start.look().expect("looked at")
                };
                assert!(looked.is_dir(), "{case}");
                let real = root.join("real");
                fs::rename(&real, root.join("real-was-here")).unwrap();
                if a_link {
                    std::os::unix::fs::symlink(&outside, &real).unwrap();
                } else {
                    fs::create_dir(&real).unwrap();
                    fs::write(real.join("other"), b"").unwrap();
                }
                let entered = if through {
                    start.enter_through()
                } else {
                    start.enter()
                };
                assert_eq!(
                    names_in(entered.unwrap_or_else(|e| panic!("{case}: entered: {e}"))),
                    ["inside"],
                    "{case}"
                );
            }
        }
    }

    /// A start's directory is reached by ONE walk beneath the root held, as
    /// it is judged — never found by its path first and reached after: a
    /// directory on the way exchanged for another, at the moment the old way
    /// came to reach the place its path had named, is not where the start
    /// is looked at. Found by its path and then reached, the start was
    /// looked at in the directory put there.
    #[test]
    fn a_start_is_reached_by_one_walk_never_judged_by_its_path_first() {
        for &(way, off) in crate::copy::EACH_WAY {
            let (_tmp, root, _outside) = module();
            let _switched = crate::copy::kernel_walk_switched(&root, off);
            fs::write(root.join("real/inside"), b"the one judged").unwrap();
            let (real, moved) = (root.join("real"), root.join("real-was-here"));
            let hook = super::before_each_entering(move |path| {
                if path == real.as_path() && !moved.exists() {
                    fs::rename(&real, &moved).unwrap();
                    fs::create_dir(&real).unwrap();
                    fs::write(real.join("inside"), b"x").unwrap();
                }
            });
            let start = Start::at(&root.join("real/inside"), Some(&root)).expect("reached");
            let looked = start.look().expect("looked at");
            drop(hook);
            assert_eq!(looked.len, b"the one judged".len() as u64, "{way}");
        }
    }

    /// A link whose way climbs above the root and comes back into it by
    /// name — `alias -> ../module/real`, from the root `module` — is
    /// followed, on the way to a start and at the start, as the listing has
    /// always followed it (where it leads, through every link, lies in the
    /// root); one that climbs out and stays out is refused. The copy's walk
    /// refuses the first too: a writer never leaves its destination.
    #[test]
    fn a_link_that_climbs_out_and_back_in_by_name_is_followed() {
        for &(way, off) in crate::copy::EACH_WAY {
            let (_tmp, root, _outside) = module();
            let _switched = crate::copy::kernel_walk_switched(&root, off);
            std::os::unix::fs::symlink("../module/real", root.join("alias")).unwrap();
            std::os::unix::fs::symlink("../outside", root.join("away")).unwrap();
            let on_the_way = Start::at(&root.join("alias/inside"), Some(&root))
                .unwrap_or_else(|e| panic!("{way}: on the way: {e}"));
            assert_eq!(
                on_the_way.look().expect("looked at").kind,
                crate::listing::Kind::File,
                "{way}"
            );
            for typed in ["alias/", "alias"] {
                let start = Start::at(&root.join(typed), Some(&root)).expect("reached");
                let entered = if typed.ends_with('/') {
                    start.look().expect("looked at");
                    start.enter()
                } else {
                    start.look_through().expect("followed");
                    start.enter_through()
                };
                assert_eq!(
                    names_in(entered.unwrap_or_else(|e| panic!("{way}, {typed}: {e}"))),
                    ["inside"],
                    "{way}, {typed}"
                );
            }
            let refused = Start::at(&root.join("away/"), Some(&root))
                .and_then(|start| start.look())
                .expect_err(way);
            assert!(
                crate::path_safety::leads_out_of_the_root(&refused),
                "{way}: {refused:?}"
            );
        }
    }

    /// TREE_FIDELITY D12 (slice 2): a way that climbs above the root and
    /// comes back in is WALKED from there, as the kernel walks it — never
    /// read by its names. `back -> ../module/hop/../marker`, where `hop` is
    /// a link to `far/place`, is `far/marker`: the directory above where
    /// `hop` POINTS, not the root's own `marker`, which is what the names
    /// say. And a target typed as a directory stays one after the climb:
    /// `../module/real/inside/` is no directory, as `real/inside/` is none.
    /// Read by its names once it had climbed, the first was the root's
    /// `marker` — a directory, for a file — `above/` listed the root, and
    /// the second was read as the file.
    #[test]
    fn a_way_that_climbs_and_comes_back_is_walked_not_read_by_its_names() {
        for &(way, off) in crate::copy::EACH_WAY {
            let (_tmp, root, _outside) = module();
            let _switched = crate::copy::kernel_walk_switched(&root, off);
            fs::create_dir_all(root.join("far/place")).unwrap();
            fs::write(root.join("far/marker"), b"").unwrap();
            fs::create_dir(root.join("marker")).unwrap();
            for (target, name) in [
                ("far/place", "hop"),
                ("../module/hop/../marker", "back"),
                ("../module/hop/..", "above"),
                ("../module/real/inside/", "typed"),
                ("real/inside/", "plain"),
            ] {
                std::os::unix::fs::symlink(target, root.join(name)).unwrap();
            }
            let reached = |start: &str| {
                Start::at(&root.join(start), Some(&root))
                    .unwrap_or_else(|e| panic!("{way}, {start}: {e}"))
            };
            assert_eq!(
                reached("back").look_through().expect("followed").kind,
                crate::listing::Kind::File,
                "{way}: back"
            );
            assert_eq!(
                reached("above/marker").look().expect("looked at").kind,
                crate::listing::Kind::File,
                "{way}: above/marker"
            );
            let above = reached("above/");
            above.look().expect("looked at");
            assert_eq!(
                names_in(above.enter().unwrap_or_else(|e| panic!("{way}: {e}"))),
                ["marker", "place"],
                "{way}: above/"
            );
            for name in ["typed", "plain"] {
                let case = format!("{way}, {name}");
                let refused = match Start::at(&root.join(name), Some(&root)) {
                    Err(error) => error,
                    Ok(start) => start.look_through().expect_err(&case),
                };
                assert_eq!(
                    refused.raw_os_error(),
                    Some(libc::ENOTDIR),
                    "{case}: {refused:?}"
                );
            }
        }
    }

    /// A start whose way leads out of the root — a link on the way to a tree
    /// outside it, or a `..` above it — is refused as the listing has always
    /// refused one, `Permission denied` in its own words, and the refusal is
    /// told by its TYPE ([`crate::path_safety::leads_out_of_the_root`]). One
    /// whose way stays inside is read, as before. Found by its path, the
    /// refusal was a `Permission denied` of no type: told by its words alone.
    #[test]
    fn a_start_whose_way_leads_out_is_refused_by_a_type() {
        for &(way, off) in crate::copy::EACH_WAY {
            let (_tmp, root, outside) = module();
            let _switched = crate::copy::kernel_walk_switched(&root, off);
            std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
            std::os::unix::fs::symlink("..", root.join("up")).unwrap();
            for start in ["out/leaked", "out/", "up/outside/leaked", "up/outside/"] {
                let case = format!("{way}, {start}");
                let at = root.join(start);
                let refused = match Start::at(&at, Some(&root)) {
                    Err(error) => error,
                    Ok(start) => start.look().expect_err(&case),
                };
                assert!(
                    crate::path_safety::leads_out_of_the_root(&refused),
                    "{case}: {refused:?}"
                );
                assert_eq!(
                    refused.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "{case}"
                );
                assert_eq!(
                    refused.to_string(),
                    "it leads out of the directory it is read in",
                    "{case}"
                );
            }
            let inside = Start::at(&root.join("link/inside"), Some(&root)).expect("reached");
            assert_eq!(
                inside.look().expect("looked at").kind,
                crate::listing::Kind::File,
                "{way}"
            );
            assert!(Path::new(&root.join("real/inside")).exists());
        }
    }
}

#[cfg(all(test, unix))]
mod open_entry_tests {
    //! TREE_FIDELITY D2 (slice 2): an entry a walk looked at is opened by its
    //! name in the directory that holds it and never through a link standing
    //! at that name (`Directory::open_entry`) — the scan's probe and its read
    //! of a file of several names open what the walk saw so.
    use super::Directory;
    use std::os::unix::fs::symlink;
    use std::os::unix::io::AsRawFd as _;

    /// A directory reached by its name from a held one (`search_in`: a
    /// walk's way back down past its bound, a root taken from a hold, a look
    /// beneath one) is never reached through a link standing at that name,
    /// whatever the link points to. Opened without the refusal, every guard
    /// of the walk and of `mirror`'s plan stayed green.
    #[test]
    fn a_directory_is_not_reached_by_name_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, outside) = (tmp.path().join("dir"), tmp.path().join("outside"));
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, dir.join("out")).unwrap();
        symlink("real", dir.join("in")).unwrap();
        let held = std::fs::File::open(&dir).unwrap();
        let reach =
            |name: &str| crate::held::search_in(held.as_raw_fd(), std::ffi::OsStr::new(name));
        assert!(reach("real").is_ok(), "a directory at the name is reached");
        for link in ["out", "in"] {
            let refused = reach(link).expect_err(link).raw_os_error();
            assert!(
                matches!(refused, Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)),
                "{link}: the system's own refusal of a link, {refused:?}"
            );
        }
    }

    /// A link at the name — to a file outside the directory, to one inside
    /// it, to nothing — is refused with the system's own refusal (`ELOOP`),
    /// whatever it points to; a file at the name opens.
    #[test]
    fn a_name_that_is_a_link_is_not_opened_through() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, outside) = (tmp.path().join("dir"), tmp.path().join("outside.txt"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, b"outside").unwrap();
        std::fs::write(dir.join("file.txt"), b"inside").unwrap();
        symlink(&outside, dir.join("out")).unwrap();
        symlink("file.txt", dir.join("in")).unwrap();
        symlink("nothing", dir.join("dangling")).unwrap();
        let held = std::fs::File::open(&dir).unwrap();
        let mut listing = Directory::of_held_root(held.as_raw_fd(), dir.clone()).unwrap();
        let mut seen = Vec::new();
        while let Some(entry) = listing.next_entry() {
            let entry = entry.unwrap();
            let name = entry.name().to_string_lossy().into_owned();
            let opened = listing.open_entry(&entry, libc::O_RDONLY | libc::O_NONBLOCK);
            match name.as_str() {
                "file.txt" => assert!(opened.is_ok(), "{name}: {opened:?}"),
                _ => assert_eq!(
                    opened.err().and_then(|error| error.raw_os_error()),
                    Some(libc::ELOOP),
                    "{name}: a link at the name is not opened through"
                ),
            }
            seen.push(name);
        }
        seen.sort();
        assert_eq!(seen, ["dangling", "file.txt", "in", "out"]);
    }
}
