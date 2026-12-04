//! TREE_FIDELITY D2 (slice 2): the rooted read — a source's bytes are read
//! from the entry the walk saw, beneath the source's root.
//!
//! A transfer's source root is HELD, open, from the moment the source is
//! made, and every file read beneath it is opened from that directory,
//! never by a path looked up again from the top: on Linux by the kernel's
//! own walk, which refuses a link anywhere on the way and at the name
//! itself (`openat2`, `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`); where the
//! kernel has no `openat2`, and off Linux, one name at a time, none of them
//! followed (`openat`, `O_NOFOLLOW`). The walk never enters a link and
//! never sends one, so nothing a transfer reads lies through one: a
//! directory on the way, or the file itself, exchanged for a link between
//! the walk and the read is not followed — the read fails, as THAT file's
//! failure, and the rest is read.
//!
//! The root itself is the operand as it was typed ([`RootLink`],
//! TREE_FIDELITY D3, `tf-5e`): typed with a `/` after it, a link at it is
//! followed, once, when it is held, as it always was; typed with nothing
//! after its last name, the operand is the entry itself — its directory is
//! held, and its own name is looked at and read there, never followed: a
//! link standing there is the transfer's one entry, carried as a link.
//!
//! Off Unix a file is opened by its path, as before: nothing here has been
//! run on Windows to promise more.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::generated::FileHeader;

/// TREE_FIDELITY D3 (slice 5, `tf-5e`): what a link standing at a
/// transfer's source operand is to the transfer — one fact, read once from
/// how the operand was typed, where the operand becomes the source this
/// transfer holds, and carried from there as this value (D-2026-11-24-1: no
/// later look at a path's spelling decides it). The fact travels to that
/// point as the operand itself: the path the command line was given, its
/// `/` kept; on the wire the source path's `/` after it (cr-uv2-1,
/// [`crate::path_posix::source_path_to_posix`]); a saved job and a run's
/// record keep the operand as typed (`SpecEndpoint`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootLink {
    /// Typed with nothing after its last name (`link`): the entry itself —
    /// a link there is the transfer's one entry, carried as a link, dangling
    /// or not, whatever it points to; never followed.
    Itself,
    /// Typed as a directory (`link/`, `link/.`), or with no last name of
    /// its own (`..`, a root), or — on Windows, whose source carries no
    /// links yet — any way at all: a link there is followed, once, as it
    /// always was.
    Followed,
}

impl RootLink {
    /// What `operand`, a path on this machine as it was typed, says.
    pub fn as_typed(operand: &Path) -> Self {
        let has_a_name = matches!(
            operand.components().next_back(),
            Some(std::path::Component::Normal(_))
        );
        if cfg!(unix) && has_a_name && !crate::path_posix::typed_as_directory(operand) {
            Self::Itself
        } else {
            Self::Followed
        }
    }

    /// Whether something stands at `operand` as this says it is taken: the
    /// entry itself (a link to nothing is there), or what it points to.
    pub fn there(self, operand: &Path) -> bool {
        self.not_there(operand).is_none()
    }

    /// TREE_FIDELITY D3 (`tf-5j`, ledger F106): why `operand` cannot be
    /// taken as this says it is taken — `None` where it can: the entry
    /// itself (a link to nothing is there), or what it points to, which
    /// typed with a `/` after it must be a directory. Otherwise the system's
    /// own answer: `No such file or directory` where nothing is (a link
    /// typed through that points to nothing among them), `Not a directory`
    /// for what is none typed as one (a link to a file typed `link/`) — the
    /// one fact every route refuses such an operand by, in
    /// [`not_as_typed`]'s words.
    pub fn not_there(self, operand: &Path) -> Option<io::Error> {
        match self {
            Self::Itself => std::fs::symlink_metadata(operand).err(),
            Self::Followed => std::fs::metadata(operand).err(),
        }
    }

    /// What a source path a peer sent says (`HOST:/module/path`, as the wire
    /// carries it — a `/` after it when it was typed as a directory). The
    /// module's own root — the empty path, or `.` — is the daemon's, and is
    /// followed as its configuration names it.
    pub fn of_wire(path: &str) -> Self {
        let typed = path.as_bytes();
        if crate::admin::operand::names_a_directory(typed)
            || crate::admin::operand::is_the_root(typed)
        {
            Self::Followed
        } else {
            Self::as_typed(Path::new(path))
        }
    }
}

/// TREE_FIDELITY D3 (`tf-5j`, ledger F106): the words a source operand is
/// refused in, on every route, when it is not what it was typed as
/// ([`RootLink::not_there`]): the operand as it was given, and the system's
/// own answer for it — `source 'link/': Not a directory`, `source
/// 'dangling/': No such file or directory`, as `cp` says them. They were
/// three: "source path does not exist" here (of a link to a file too), "Not
/// a directory" from a daemon, and `INTERNAL … enumeration root does not
/// exist` from a daemon for a link to nothing, or for nothing at all.
pub fn not_as_typed(operand: &str, why: &io::Error) -> String {
    format!("source '{operand}': {}", crate::disk_usage::os_reason(why))
}

/// The system's error for what stands where a directory was typed and is
/// none — the one a source typed as a directory is refused by.
pub fn no_directory() -> io::Error {
    #[cfg(unix)]
    {
        io::Error::from_raw_os_error(libc::ENOTDIR)
    }
    #[cfg(not(unix))]
    {
        io::Error::new(io::ErrorKind::NotADirectory, "Not a directory")
    }
}

/// A transfer's source root, held (Unix) — see the module.
pub struct SourceRoot {
    path: PathBuf,
    /// The root's directory, held — or, for a root that is one file held
    /// as such ([`Self::reach_within`]), the directory that holds it.
    #[cfg(unix)]
    held: std::sync::OnceLock<std::os::unix::io::OwnedFd>,
    /// A root that is one file: its name in the directory held.
    #[cfg(unix)]
    leaf: Option<std::ffi::CString>,
    /// TREE_FIDELITY D3 (`tf-5e`): `leaf` is the operand itself
    /// ([`RootLink::Itself`]) — what stands at that name is the entry, a
    /// link among them, looked at and read in the directory held.
    #[cfg(unix)]
    itself: bool,
}

impl std::fmt::Debug for SourceRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceRoot")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// TREE_FIDELITY D2: a file to be read beneath a source's root was reached
/// through a link, or is one — exchanged since the walk saw it — and is not
/// read. Carried as this type inside the `io::Error`, so a caller tells it
/// by its type, never by its words (D-2026-11-24-1).
#[derive(Debug)]
pub struct ThroughALink {
    /// The file, by its path below the root.
    pub relative: PathBuf,
}

impl std::fmt::Display for ThroughALink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a link stands at `{}` in the source, or on the way to it, and nothing is read \
             through a link",
            self.relative.display()
        )
    }
}

impl std::error::Error for ThroughALink {}

/// Whether `error` is a [`ThroughALink`] refusal.
pub fn is_through_a_link(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<ThroughALink>())
}

impl SourceRoot {
    /// The root at `path`, held now (Unix) — or, where it cannot be held
    /// yet (not there), at the first read beneath it.
    pub fn hold(path: impl Into<PathBuf>) -> Self {
        let root = Self {
            path: path.into(),
            #[cfg(unix)]
            held: std::sync::OnceLock::new(),
            #[cfg(unix)]
            leaf: None,
            #[cfg(unix)]
            itself: false,
        };
        #[cfg(unix)]
        let _ = root.directory();
        root
    }

    /// TREE_FIDELITY D3 (`tf-5e`): the root at `path` as the operand was
    /// typed ([`RootLink`]). [`RootLink::Followed`]: [`Self::hold`]. Itself
    /// (Unix): the directory that holds its last name is held — reached by
    /// its path, a link on the way to it followed as the operand's way always
    /// was — and the last name is opened in it as a directory, never through
    /// a link (`O_NOFOLLOW`): a directory there is held and walked; anything
    /// else — a file, a link, nothing — is the root's one entry, looked at
    /// and read in the directory held, by its name, never followed.
    pub fn hold_as_typed(path: impl Into<PathBuf>, link: RootLink) -> Self {
        let path = path.into();
        #[cfg(unix)]
        if link == RootLink::Itself {
            if let Some(root) = Self::hold_itself(&path) {
                return root;
            }
        }
        let _ = link;
        Self::hold(path)
    }

    /// [`Self::hold_as_typed`] for [`RootLink::Itself`]: `None` where the
    /// directory that holds it cannot be held (it is not there: nor is the
    /// root, which the walk then says).
    #[cfg(unix)]
    fn hold_itself(path: &Path) -> Option<Self> {
        let name = path.file_name()?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let holding = unix::open_path(parent, unix::TO_SEARCH | libc::O_DIRECTORY).ok()?;
        Some(Self::itself_in(path, holding, name))
    }

    /// The root at `path` whose last name `name` stands in the directory
    /// `holding`, as itself: a directory there, entered by its name and
    /// never through a link, is the root held; anything else — or nothing —
    /// is the root's one entry, by its name in `holding`.
    #[cfg(unix)]
    fn itself_in(path: &Path, holding: std::os::unix::io::OwnedFd, name: &std::ffi::OsStr) -> Self {
        use std::os::unix::io::AsRawFd as _;
        let held = std::sync::OnceLock::new();
        match crate::held::search_in(holding.as_raw_fd(), name) {
            Ok(directory) => {
                let _ = held.set(directory);
                Self {
                    path: path.to_path_buf(),
                    held,
                    leaf: None,
                    itself: true,
                }
            }
            // A link there (`ELOOP`, `ENOTDIR` for a link opened as a
            // directory), a file, nothing at all: the one entry, by its
            // name in the directory that holds it. A name that holds a NUL
            // cannot be one; the root as before.
            Err(_) => match unix::c_name(name) {
                Ok(leaf) => {
                    let _ = held.set(holding);
                    Self {
                        path: path.to_path_buf(),
                        held,
                        leaf: Some(leaf),
                        itself: true,
                    }
                }
                Err(_) => Self::hold(path),
            },
        }
    }

    /// The root at `path` as `directory` holds it — reached by whoever
    /// opened it (a daemon, from its module's root by descriptor).
    #[cfg(unix)]
    pub fn held(path: impl Into<PathBuf>, directory: std::os::unix::io::OwnedFd) -> Self {
        let held = std::sync::OnceLock::new();
        let _ = held.set(directory);
        Self {
            path: path.into(),
            held,
            leaf: None,
            itself: false,
        }
    }

    /// TREE_FIDELITY D10 (slice 2): the root at `path` as the directory
    /// `held` holds it at `place` beneath it — `held` itself, a copy of its
    /// descriptor, when `place` is empty; otherwise reached from it a name
    /// at a time, none of them followed. A walk of this root lists what lies
    /// beneath that directory, whatever `path` names since. `NotFound`
    /// where `place` is not there.
    #[cfg(unix)]
    pub(crate) fn held_beneath(
        path: impl Into<PathBuf>,
        held: &std::os::unix::io::OwnedFd,
        place: &Path,
    ) -> io::Result<Self> {
        use std::os::unix::io::AsRawFd as _;
        let mut here = held.try_clone()?;
        for component in place.components() {
            let std::path::Component::Normal(name) = component else {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            };
            here = crate::held::search_in(here.as_raw_fd(), name)?;
        }
        Ok(Self::held(path, here))
    }

    /// TREE_FIDELITY D12 (slice 2): the source root at `path`, reached by a
    /// resolver that keeps it inside `within` — a daemon's module root,
    /// canonical. Where it leads, through every link, must lie in `within`;
    /// that place, a path with no link in it, is then opened from `/` one
    /// name at a time and never through a link, and held: the root is the
    /// directory the check judged, never what its path names later. A root
    /// that is one file is held as its directory and its name there. Not
    /// there: `None` — the scan says so, as of any path. Leading out of
    /// `within`: an error of kind `PermissionDenied`.
    #[cfg(unix)]
    pub fn reach_within(path: &Path, within: &Path) -> io::Result<Option<Self>> {
        Self::reach_within_as(path, within, RootLink::Followed)
    }

    /// TREE_FIDELITY D3, D12 (`tf-5e`): [`Self::reach_within`] as the operand
    /// was typed ([`RootLink`]). Itself: the directory that holds its last
    /// name — every link on the way to it resolved — must lie in `within`,
    /// and is opened from `/` one name at a time, never through a link, and
    /// held; the last name is then had in it as itself ([`Self::hold_as_typed`]),
    /// never followed: a link there that leads out of `within` is a link,
    /// read where it stands, and nothing it points to is looked at. The root
    /// of `within` itself is followed, as `within` names it. Not there:
    /// `None`, as [`Self::reach_within`].
    #[cfg(unix)]
    pub fn reach_within_as(path: &Path, within: &Path, link: RootLink) -> io::Result<Option<Self>> {
        if link == RootLink::Itself {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                let parent = match std::fs::canonicalize(parent) {
                    Ok(parent) => parent,
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                };
                if parent.starts_with(within) {
                    let holding = crate::held::directory_unlinked(&parent)?;
                    let root = Self::itself_in(path, holding, name);
                    // Nothing at its name: nothing to hold, as of any path.
                    if root.leaf.is_some()
                        && root.look_at_itself().is_some_and(|looked| {
                            looked.is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                        })
                    {
                        return Ok(None);
                    }
                    return Ok(Some(root));
                }
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} leads out of the module", path.display()),
                ));
            }
        }
        let canonical = match std::fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !canonical.starts_with(within) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} leads out of the module", path.display()),
            ));
        }
        match crate::held::directory_unlinked(&canonical) {
            Ok(directory) => Ok(Some(Self::held(path, directory))),
            // No directory at its last name: a file, held by its directory.
            // (A link come there since is refused when it is opened.)
            Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                let (Some(parent), Some(name)) = (canonical.parent(), canonical.file_name()) else {
                    return Err(error);
                };
                let directory = crate::held::directory_unlinked(parent)?;
                let held = std::sync::OnceLock::new();
                let _ = held.set(directory);
                Ok(Some(Self {
                    path: path.to_path_buf(),
                    held,
                    leaf: Some(unix::c_name(name)?),
                    itself: false,
                }))
            }
            Err(error) => Err(error),
        }
    }

    /// The root's path, as the transfer names it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// TREE_FIDELITY D3 (`tf-5e`): what stands at the root's own name, looked
    /// at as itself in the directory that holds it (`fstatat`,
    /// `AT_SYMLINK_NOFOLLOW`) — where the root is the operand itself and no
    /// directory ([`RootLink::Itself`]); `None` otherwise.
    #[cfg(unix)]
    pub(crate) fn look_at_itself(&self) -> Option<io::Result<crate::held::Stat>> {
        use std::os::unix::ffi::OsStrExt as _;
        let leaf = self.leaf.as_ref().filter(|_| self.itself)?;
        let directory = match self.directory() {
            Ok(directory) => directory,
            Err(error) => return Some(Err(error)),
        };
        Some(crate::held::stat_in(
            directory,
            std::ffi::OsStr::from_bytes(leaf.to_bytes()),
        ))
    }

    /// TREE_FIDELITY D3 (`tf-5e`): what the link at the root's own name
    /// holds, as bytes — read in the directory that holds it (`readlinkat`),
    /// never through it — where the root is the operand itself and no
    /// directory; `None` otherwise. What stands there by then and is no
    /// link is the system's `EINVAL`: nothing of it is read.
    #[cfg(unix)]
    pub(crate) fn read_itself_as_a_link(&self) -> Option<io::Result<Vec<u8>>> {
        let leaf = self.leaf.as_ref().filter(|_| self.itself)?;
        before_the_root_link_is_read(&self.path);
        let directory = match self.directory() {
            Ok(directory) => directory,
            Err(error) => return Some(Err(error)),
        };
        let mut held = vec![0u8; libc::PATH_MAX as usize + 1];
        // SAFETY: the directory is open for the call, the name is a
        // NUL-terminated string and `held` a buffer of the length given, each
        // outliving it.
        let read = unsafe {
            libc::readlinkat(
                directory,
                leaf.as_ptr(),
                held.as_mut_ptr().cast(),
                held.len(),
            )
        };
        if read < 0 {
            return Some(Err(io::Error::last_os_error()));
        }
        held.truncate(read as usize);
        Some(Ok(held))
    }

    /// Where the file `header` names lies below the root: its raw name
    /// bytes when it carries them, its text otherwise; empty for the root
    /// itself.
    pub fn relative_of(header: &FileHeader) -> PathBuf {
        match header.raw_relative_path.as_deref() {
            Some(raw) => crate::raw_name::path_from_raw(raw),
            None => PathBuf::from(&header.relative_path),
        }
    }

    /// The file `header` names, opened as [`Self::open_regular`] opens it.
    pub fn open_header(&self, header: &FileHeader) -> io::Result<File> {
        self.open_regular(&Self::relative_of(header))
    }

    /// The regular file at `relative` beneath the root — the root itself
    /// when `relative` is empty — opened to be read without waiting (a FIFO
    /// put in its place cannot hold the read), and kept only if what was
    /// opened is a regular file. On Unix never through a link, on the way
    /// or at the name: that is a [`ThroughALink`].
    pub fn open_regular(&self, relative: &Path) -> io::Result<File> {
        let file = self.open_to_read(relative)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other(format!(
                "{} is not a regular file",
                self.path.join(relative).display()
            )));
        }
        Ok(file)
    }

    /// What stands at `relative` beneath the root — the root itself when
    /// it is empty — opened to be read without waiting, whatever it is
    /// ([`crate::copy::open_to_read`]); on Unix never through a link.
    pub fn open_to_read(&self, relative: &Path) -> io::Result<File> {
        #[cfg(unix)]
        if let Some(leaf) = &self.leaf {
            return self.open_leaf(leaf, relative);
        }
        if relative.as_os_str().is_empty() {
            return crate::copy::open_to_read(&self.path);
        }
        before_a_rooted_read(&self.path.join(relative));
        #[cfg(unix)]
        {
            Ok(File::from(self.open_beneath(relative)?))
        }
        #[cfg(not(unix))]
        {
            crate::copy::open_to_read(&self.path.join(relative))
        }
    }

    /// TREE_FIDELITY D2 (slice 2): the directory the root is, held — for
    /// the walk of what lies beneath it ([`crate::enumeration`]). An error
    /// where the root is no directory to be held: one file (held by its
    /// directory, [`Self::reach_within`], or by nothing), nothing at all,
    /// or a directory that cannot be opened to be searched.
    #[cfg(unix)]
    pub(crate) fn held_directory(&self) -> io::Result<std::os::unix::io::RawFd> {
        if self.leaf.is_some() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        self.directory()
    }

    /// The held directory, held now if it was not yet: the root as typed,
    /// a link at it followed.
    #[cfg(unix)]
    fn directory(&self) -> io::Result<std::os::unix::io::RawFd> {
        use std::os::unix::io::AsRawFd as _;
        if let Some(held) = self.held.get() {
            return Ok(held.as_raw_fd());
        }
        let opened = unix::open_path(&self.path, unix::TO_SEARCH | libc::O_DIRECTORY)?;
        // Two first reads at once: one hold is kept, the other let go.
        let _ = self.held.set(opened);
        Ok(self.held.get().expect("set just above").as_raw_fd())
    }

    #[cfg(unix)]
    fn open_beneath(&self, relative: &Path) -> io::Result<std::os::unix::io::OwnedFd> {
        use std::path::Component;
        let names = relative
            .components()
            .map(|component| match component {
                Component::Normal(name) => Ok(name),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is no name below the source", relative.display()),
                )),
            })
            .collect::<io::Result<Vec<_>>>()?;
        let root = self.directory()?;
        let to_read = libc::O_RDONLY | libc::O_NONBLOCK;
        #[cfg(target_os = "linux")]
        if !crate::copy::kernel_walk_off(&self.path) {
            if let Some(opened) = self.open_by_the_kernel(root, relative, to_read)? {
                return Ok(opened);
            }
        }
        unix::walk(root, &names, to_read).map_err(|error| match error {
            unix::Walked::ThroughALink => self.through_a_link(relative),
            unix::Walked::Failed(error) => error,
        })
    }

    /// [`Self::open_beneath`] by the kernel's walk (Linux): `Ok(None)` where
    /// there is no such walk to be had, for the walk a name at a time.
    #[cfg(target_os = "linux")]
    fn open_by_the_kernel(
        &self,
        root: std::os::unix::io::RawFd,
        relative: &Path,
        to_read: libc::c_int,
    ) -> io::Result<Option<std::os::unix::io::OwnedFd>> {
        match crate::copy::openat2_resolving(
            root,
            relative,
            to_read | libc::O_NOFOLLOW,
            0,
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS,
        ) {
            Ok(opened) => Ok(Some(opened)),
            // No `openat2` here (a kernel before 5.6, or a filter that
            // refuses it): a name at a time.
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
                Ok(None)
            }
            // `RESOLVE_NO_SYMLINKS`: a link met anywhere on the way.
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                Err(self.through_a_link(relative))
            }
            Err(error) => Err(error),
        }
    }

    /// A root that is one file, held by its directory: the file itself,
    /// opened by its name there, never through a link; nothing is below it.
    #[cfg(unix)]
    fn open_leaf(&self, leaf: &std::ffi::CStr, relative: &Path) -> io::Result<File> {
        if !relative.as_os_str().is_empty() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        before_a_rooted_read(&self.path);
        let directory = self.directory()?;
        match unix::open_at(
            directory,
            leaf,
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW,
        ) {
            Ok(opened) => Ok(File::from(opened)),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(self.through_a_link(
                Path::new(self.path.file_name().unwrap_or(self.path.as_os_str())),
            )),
            Err(error) => Err(error),
        }
    }

    #[cfg(unix)]
    fn through_a_link(&self, relative: &Path) -> io::Error {
        io::Error::other(ThroughALink {
            relative: relative.to_path_buf(),
        })
    }
}

/// TREE_FIDELITY D10 (slice 2): looks at entries beneath a held root by
/// their names — each directory on the way opened in the one before, never
/// through a link, and the entry looked at in the last, itself. What it
/// finds is what lies beneath the held directory, whatever a path to it
/// names. `R` is how the root is held: borrowed, or shared (`Arc`) by a
/// reader that outlives the borrow.
///
/// The directories on the way to the last entry looked at are kept, held,
/// at most [`LooksBeneath::HOLDS`] of them from the root down: a look in a
/// directory below them, or beside the last, opens only the names it does
/// not share with the last look's way — one, where looks follow a walk
/// that goes down a directory at a time.
#[cfg(unix)]
pub(crate) struct LooksBeneath<R: std::borrow::Borrow<SourceRoot>> {
    root: R,
    /// The directories from the root down to the one last looked in, each
    /// by its name and held.
    chain: Vec<(std::ffi::OsString, std::os::unix::io::OwnedFd)>,
}

#[cfg(unix)]
impl<R: std::borrow::Borrow<SourceRoot>> LooksBeneath<R> {
    /// At most this many directories of the way are kept held — the walk's
    /// own bound ([`crate::enumeration::WALK_HOLDS`]); a deeper way is
    /// opened below them for each look.
    const HOLDS: usize = crate::enumeration::WALK_HOLDS;

    pub(crate) fn of(root: R) -> Self {
        Self {
            root,
            chain: Vec::new(),
        }
    }

    /// The entry at `relative` beneath the root, itself.
    pub(crate) fn look(
        &mut self,
        relative: &Path,
    ) -> io::Result<crate::enumeration::EntryMetadata> {
        self.in_its_directory(relative, |at, name| {
            crate::held::stat_in(at, name)
                .map(|found| crate::enumeration::EntryMetadata::of_stat(&found))
        })
    }

    /// TREE_FIDELITY D8 (slice 5): what the link at `relative` beneath the
    /// root holds, as bytes — read in the directory that holds it
    /// (`readlinkat`), never through a link on the way.
    pub(crate) fn read_link(&mut self, relative: &Path) -> io::Result<Vec<u8>> {
        use std::os::unix::ffi::OsStrExt as _;
        self.in_its_directory(relative, |at, name| {
            let name = std::ffi::CString::new(name.as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let mut held = vec![0u8; libc::PATH_MAX as usize + 1];
            // SAFETY: the directory is open for the call, the name is a
            // NUL-terminated string and `held` a buffer of the length given,
            // each outliving it.
            let read = unsafe {
                libc::readlinkat(at, name.as_ptr(), held.as_mut_ptr().cast(), held.len())
            };
            if read < 0 {
                return Err(io::Error::last_os_error());
            }
            held.truncate(read as usize);
            Ok(held)
        })
    }

    /// `then` asked of the directory holding the entry at `relative`, held
    /// beneath the root, and the entry's own name in it.
    fn in_its_directory<T>(
        &mut self,
        relative: &Path,
        then: impl FnOnce(std::os::unix::io::RawFd, &std::ffi::OsStr) -> io::Result<T>,
    ) -> io::Result<T> {
        use std::os::unix::io::AsRawFd as _;
        let (Some(name), Some(parent)) = (relative.file_name(), relative.parent()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        let steps: Vec<&std::ffi::OsStr> = parent
            .components()
            .map(|component| match component {
                std::path::Component::Normal(step) => Ok(step),
                _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
            })
            .collect::<io::Result<_>>()?;
        let root = self.root.borrow().held_directory()?;
        // The part of the way the last look shares is held already.
        let shared = self
            .chain
            .iter()
            .zip(&steps)
            .take_while(|((held, _), step)| held.as_os_str() == **step)
            .count();
        self.chain.truncate(shared);
        let mut below: Option<std::os::unix::io::OwnedFd> = None;
        for step in &steps[shared..] {
            let at = below
                .as_ref()
                .or(self.chain.last().map(|(_, held)| held))
                .map_or(root, |fd| fd.as_raw_fd());
            let reached = crate::held::search_in(at, step)?;
            if below.is_none() && self.chain.len() < Self::HOLDS {
                self.chain.push((step.to_os_string(), reached));
            } else {
                below = Some(reached);
            }
        }
        let at = below
            .as_ref()
            .or(self.chain.last().map(|(_, held)| held))
            .map_or(root, |fd| fd.as_raw_fd());
        then(at, name)
    }

    /// Which file the entry at `relative` is, where it can be looked at.
    pub(crate) fn identity(&mut self, relative: &Path) -> Option<(u64, u64)> {
        self.look(relative)
            .ok()
            .map(|found| (found.dev(), found.ino()))
    }

    /// How many directories of the way it holds now (for the guards).
    #[cfg(test)]
    pub(crate) fn held_now(&self) -> usize {
        self.chain.len()
    }
}

#[cfg(unix)]
impl SourceRoot {
    /// TREE_FIDELITY D10 (slice 2): the names the directory at `relative`
    /// beneath the root lists (up to an error the listing meets), each with
    /// its kind where the listing says —
    /// the directory reached a name at a time from the root held, never
    /// through a link on the way or at its own name; the root itself for
    /// an empty `relative`.
    pub(crate) fn list_beneath(
        &self,
        relative: &Path,
    ) -> io::Result<Vec<(std::ffi::OsString, Option<crate::listing::Kind>)>> {
        use std::os::unix::io::AsRawFd as _;
        let root = self.held_directory()?;
        let names: Vec<&std::ffi::OsStr> = relative
            .components()
            .map(|component| match component {
                std::path::Component::Normal(name) => Ok(name),
                _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
            })
            .collect::<io::Result<_>>()?;
        let path = self.path.join(relative);
        let mut listing = match names.split_last() {
            None => crate::held::Directory::of_held_root(root, path)?,
            Some((last, on_the_way)) => {
                let mut here: Option<std::os::unix::io::OwnedFd> = None;
                for name in on_the_way {
                    let at = here.as_ref().map_or(root, |fd| fd.as_raw_fd());
                    here = Some(crate::held::search_in(at, name)?);
                }
                let at = here.as_ref().map_or(root, |fd| fd.as_raw_fd());
                crate::held::Directory::named_in(at, last, path)?
            }
        };
        // What the listing gave before any error it met, as a listing by
        // path read whole gives what it could (`read_dir(…).flatten()`).
        let mut listed = Vec::new();
        while let Some(Ok(entry)) = listing.next_entry() {
            listed.push((entry.name().to_os_string(), entry.kind()));
        }
        Ok(listed)
    }
}

#[cfg(test)]
type BeforeARootedRead = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

/// Test seam: hooks run before a file is opened beneath a source's root,
/// each keyed by a path the file's path starts with — for a test to
/// exchange something on the way for a link, on whatever thread the read
/// runs. Production never sets it.
#[cfg(test)]
static BEFORE_A_ROOTED_READ: std::sync::Mutex<Vec<(PathBuf, BeforeARootedRead)>> =
    std::sync::Mutex::new(Vec::new());

/// TREE_FIDELITY D3 (`tf-5e`): the moment between the walk's look at a root
/// that is the operand itself and the read of what the link there holds —
/// the rooted read's own seam ([`before_each_rooted_read`]), so a guard that
/// exchanges what stands at the root's name for that read meets this one.
#[cfg(unix)]
fn before_the_root_link_is_read(path: &Path) {
    before_a_rooted_read(path);
}

fn before_a_rooted_read(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeARootedRead> = BEFORE_A_ROOTED_READ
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

/// Run `hook` before each rooted read of a file beneath `under` while the
/// guard lives.
#[cfg(all(test, unix))]
pub(crate) fn before_each_rooted_read(
    under: &Path,
    hook: impl Fn(&Path) + Send + Sync + 'static,
) -> impl Drop {
    struct Cleared(PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = BEFORE_A_ROOTED_READ.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    BEFORE_A_ROOTED_READ
        .lock()
        .expect("rooted-read seams")
        .push((under.to_path_buf(), std::sync::Arc::new(hook)));
    Cleared(under.to_path_buf())
}

/// Test helper: before the first rooted read beneath `root`, the directory
/// `root/name` is exchanged for a link to `to` (moved aside to
/// `root/name.saved`) — the race TREE_FIDELITY D2 closes, made certain.
#[cfg(all(test, unix))]
pub(crate) fn exchange_for_a_link_before_its_read(root: &Path, name: &str, to: &Path) -> impl Drop {
    let (at, saved, to) = (
        root.join(name),
        root.join(format!("{name}.saved")),
        to.to_path_buf(),
    );
    // Once, however many reads meet it at once: each waits until the link
    // stands.
    let once = std::sync::Once::new();
    before_each_rooted_read(root, move |_| {
        once.call_once(|| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.is_dir()) {
                std::fs::rename(&at, &saved).expect("move the directory aside");
                std::os::unix::fs::symlink(&to, &at).expect("a link in its place");
            }
        });
    })
}

#[cfg(unix)]
mod unix {
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
    use std::path::Path;

    /// How a directory on the way is opened: to be searched and no more,
    /// where the system has such a way (as `held` opens its passages).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) const TO_SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    pub(super) const TO_SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    )))]
    pub(super) const TO_SEARCH: libc::c_int = libc::O_RDONLY;

    pub(super) fn c_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    }

    fn opened(fd: libc::c_int) -> io::Result<OwnedFd> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is an open descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn open_path(path: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        let path = c_name(path.as_os_str())?;
        // SAFETY: `path` is NUL-terminated and outlives the call.
        opened(unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) })
    }

    pub(super) fn open_at(at: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: `at` is open for the call; `name` is NUL-terminated and
        // outlives it.
        opened(unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_CLOEXEC) })
    }

    /// Whether the entry `name` in `at` is a link, itself.
    fn is_link(at: RawFd, name: &CString) -> bool {
        // SAFETY: `stat` is plain integers, filled by the call.
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `at` is open for the call; `name` is NUL-terminated and
        // `found` a properly sized `stat`, both outliving it.
        (unsafe { libc::fstatat(at, name.as_ptr(), &mut found, libc::AT_SYMLINK_NOFOLLOW) }) == 0
            && found.st_mode & libc::S_IFMT == libc::S_IFLNK
    }

    pub(super) enum Walked {
        ThroughALink,
        Failed(io::Error),
    }

    /// `names` beneath `root`, one at a time from it, none followed: each
    /// directory on the way opened in the one before to be searched, the
    /// last opened with `flags`. A link met is [`Walked::ThroughALink`]:
    /// the system says a link at the name opened `O_NOFOLLOW` is `ELOOP`,
    /// and a link where a directory is asked for may be `ENOTDIR` — asked
    /// then whether it is one.
    pub(super) fn walk(
        root: RawFd,
        names: &[&OsStr],
        flags: libc::c_int,
    ) -> Result<OwnedFd, Walked> {
        let mut here: Option<OwnedFd> = None;
        for (index, name) in names.iter().enumerate() {
            let at = here.as_ref().map_or(root, |held| held.as_raw_fd());
            let name = c_name(name).map_err(Walked::Failed)?;
            let last = index + 1 == names.len();
            let step = if last {
                flags
            } else {
                TO_SEARCH | libc::O_DIRECTORY
            };
            match open_at(at, &name, step | libc::O_NOFOLLOW) {
                Ok(next) => here = Some(next),
                Err(error) => {
                    let a_link = match error.raw_os_error() {
                        Some(libc::ELOOP) => true,
                        Some(libc::ENOTDIR | libc::EMLINK) => is_link(at, &name),
                        _ => false,
                    };
                    return Err(if a_link {
                        Walked::ThroughALink
                    } else {
                        Walked::Failed(error)
                    });
                }
            }
        }
        here.ok_or_else(|| {
            Walked::Failed(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no name to open below the source",
            ))
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// TREE_FIDELITY D10 (slice 2): a root taken from a hold, and a look
    /// beneath one, reach each directory by its name in the one before and
    /// never through a link standing at that name. A directory on the way
    /// that is a link to one OUTSIDE the hold — holding an entry of the same
    /// name — is refused: nothing outside is taken for the root, or looked
    /// at. Reached through the link, the root was the directory outside and
    /// the look answered with the file outside — and no other guard said so.
    #[test]
    fn a_way_beneath_a_hold_goes_through_no_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let (held_at, outside) = (top.join("held"), top.join("outside"));
        std::fs::create_dir_all(held_at.join("real/sub")).unwrap();
        std::fs::write(held_at.join("real/sub/file"), b"inside").unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("sub/file"), b"outside, and longer").unwrap();
        symlink(&outside, held_at.join("away")).unwrap();
        let hold = std::os::unix::io::OwnedFd::from(std::fs::File::open(&held_at).unwrap());

        // A root beneath the hold.
        assert!(
            SourceRoot::held_beneath(held_at.join("real/sub"), &hold, Path::new("real/sub"))
                .is_ok(),
            "a place with no link on its way is reached"
        );
        for place in ["away/sub", "away"] {
            assert!(
                SourceRoot::held_beneath(held_at.join(place), &hold, Path::new(place)).is_err(),
                "{place}: a root is not reached through a link, nor is a link taken for it"
            );
        }

        // A look beneath it.
        let root = SourceRoot::held_beneath(&held_at, &hold, Path::new("")).unwrap();
        let mut looks = LooksBeneath::of(&root);
        assert_eq!(
            looks
                .look(Path::new("real/sub/file"))
                .expect("looked at")
                .len(),
            6
        );
        let through = looks
            .look(Path::new("away/sub/file"))
            .map(|found| found.len());
        assert!(
            through.is_err(),
            "nothing is looked at through a link: {through:?}"
        );
        assert_eq!(looks.identity(Path::new("away/sub/file")), None);
    }

    /// TREE_FIDELITY D10 (slice 2): looks that follow a walk down a tree
    /// deeper than the directories they keep held answer each entry
    /// rightly — the same as a look by its path — and never hold more than
    /// their bound.
    #[test]
    fn looks_beneath_a_hold_keep_their_way_within_a_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let mut here = top.clone();
        let mut places = Vec::new();
        for level in 0..(LooksBeneath::<&SourceRoot>::HOLDS + 6) {
            for sibling in ["a", "z"] {
                std::fs::create_dir_all(here.join(format!("{sibling}{level}"))).unwrap();
                std::fs::write(here.join(format!("{sibling}{level}/f")), vec![b'x'; level])
                    .unwrap();
                places.push(here.join(format!("{sibling}{level}/f")));
            }
            here = here.join(format!("a{level}"));
        }
        let hold = std::os::unix::io::OwnedFd::from(std::fs::File::open(&top).unwrap());
        let root = SourceRoot::held_beneath(&top, &hold, Path::new("")).unwrap();
        let mut looks = LooksBeneath::of(&root);
        for place in places.iter().chain(places.iter().rev()) {
            let relative = place.strip_prefix(&top).unwrap();
            let found = looks.look(relative).expect("looked at");
            assert_eq!(
                found.len(),
                std::fs::symlink_metadata(place).unwrap().len(),
                "{relative:?}"
            );
            assert!(
                looks.held_now() <= LooksBeneath::<&SourceRoot>::HOLDS,
                "{relative:?}: {} held",
                looks.held_now()
            );
        }
    }

    /// TREE_FIDELITY D10 (slice 2): a listing beneath a hold is of the
    /// directory at the name, never of what a link standing there points
    /// to; and a look at a name that is a link sees the link itself.
    #[test]
    fn a_listing_or_a_look_beneath_a_hold_is_never_through_a_link_at_its_name() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let (held_at, outside) = (top.join("held"), top.join("outside"));
        std::fs::create_dir_all(held_at.join("real")).unwrap();
        std::fs::write(held_at.join("real/inside"), b"inside").unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"outside").unwrap();
        symlink(&outside, held_at.join("away")).unwrap();
        let hold = std::os::unix::io::OwnedFd::from(std::fs::File::open(&held_at).unwrap());
        let root = SourceRoot::held_beneath(&held_at, &hold, Path::new("")).unwrap();
        let names = |listed: Vec<(std::ffi::OsString, Option<crate::listing::Kind>)>| {
            listed
                .into_iter()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(root.list_beneath(Path::new("real")).unwrap()),
            ["inside"]
        );
        let through = root.list_beneath(Path::new("away")).map(names);
        assert!(
            through.is_err(),
            "a link at the name is not listed through: {through:?}"
        );
        let mut looks = LooksBeneath::of(&root);
        let link = looks.look(Path::new("away")).expect("the link itself");
        assert!(link.is_symlink(), "a look sees the link, not its target");
    }
    use std::os::unix::fs::symlink;

    /// A source root `src` holding `d/f.txt`, and outside it `outside/`
    /// holding a `f.txt` of other bytes.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(src.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src.join("d/f.txt"), b"inside").unwrap();
        std::fs::write(outside.join("f.txt"), b"SECRET").unwrap();
        (tmp, src, outside)
    }

    fn read(file: io::Result<File>) -> io::Result<Vec<u8>> {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        file?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Each way of reading: the kernel's walk (Linux), and a name at a
    /// time — the only way elsewhere, and Linux's without `openat2`.
    fn each_way(mut check: impl FnMut(&str)) {
        check("by the kernel's walk");
        #[cfg(target_os = "linux")]
        {
            crate::copy::NO_OPENAT2.with(|no| no.set(true));
            check("a name at a time");
            crate::copy::NO_OPENAT2.with(|no| no.set(false));
        }
    }

    #[test]
    fn a_file_beneath_the_root_is_read() {
        let (_tmp, src, _) = tree();
        each_way(|way| {
            let root = SourceRoot::hold(&src);
            assert_eq!(
                read(root.open_regular(Path::new("d/f.txt"))).unwrap(),
                b"inside",
                "{way}"
            );
        });
    }

    /// The race this closes: the walk saw `d/f.txt`; before it is read,
    /// `d` is exchanged for a link out of the source. The read is refused
    /// as a link met — nothing outside is read — and says so by its type.
    #[test]
    fn a_directory_exchanged_for_a_link_before_the_read_is_not_followed() {
        each_way(|way| {
            let (_tmp, src, outside) = tree();
            let root = SourceRoot::hold(&src);
            let _seam = exchange_for_a_link_before_its_read(&src, "d", &outside);
            let refused = read(root.open_regular(Path::new("d/f.txt"))).unwrap_err();
            assert!(is_through_a_link(&refused), "{way}: {refused}");
        });
    }

    /// The same for the file itself exchanged for a link to a file outside.
    #[test]
    fn a_file_exchanged_for_a_link_before_the_read_is_not_followed() {
        each_way(|way| {
            let (_tmp, src, outside) = tree();
            let root = SourceRoot::hold(&src);
            let f = src.join("d/f.txt");
            let target = outside.join("f.txt");
            let _seam = before_each_rooted_read(&src, move |_| {
                if std::fs::symlink_metadata(&f).is_ok_and(|f| f.is_file()) {
                    std::fs::remove_file(&f).unwrap();
                    symlink(&target, &f).unwrap();
                }
            });
            let refused = read(root.open_regular(Path::new("d/f.txt"))).unwrap_err();
            assert!(is_through_a_link(&refused), "{way}: {refused}");
        });
    }

    /// And a link to a directory INSIDE the source is no way either: the walk
    /// never enters one, so nothing it saw lies through one.
    #[test]
    fn a_link_within_the_source_is_not_followed_either() {
        each_way(|way| {
            let (_tmp, src, _) = tree();
            // Relative: the kernel's walk beneath the root alone would take it.
            symlink("d", src.join("alias")).unwrap();
            let root = SourceRoot::hold(&src);
            let refused = read(root.open_regular(Path::new("alias/f.txt"))).unwrap_err();
            assert!(is_through_a_link(&refused), "{way}: {refused}");
        });
    }

    /// The root is held: a root exchanged after it was held is not read —
    /// what is read is what lies in the directory the transfer started on.
    #[test]
    fn the_root_is_the_one_held() {
        each_way(|way| {
            let (tmp, src, _) = tree();
            let root = SourceRoot::hold(&src);
            let moved = tmp.path().join("moved");
            std::fs::rename(&src, &moved).unwrap();
            std::fs::create_dir_all(src.join("d")).unwrap();
            std::fs::write(src.join("d/f.txt"), b"another").unwrap();
            assert_eq!(
                read(root.open_regular(Path::new("d/f.txt"))).unwrap(),
                b"inside",
                "{way}"
            );
            std::fs::remove_dir_all(&src).unwrap();
            std::fs::rename(&moved, &src).unwrap();
        });
    }

    /// The root typed as a link is followed, as the operand always was.
    #[test]
    fn a_root_typed_as_a_link_is_followed() {
        let (tmp, src, _) = tree();
        let alias = tmp.path().join("alias");
        symlink(&src, &alias).unwrap();
        each_way(|way| {
            let root = SourceRoot::hold(&alias);
            assert_eq!(
                read(root.open_regular(Path::new("d/f.txt"))).unwrap(),
                b"inside",
                "{way}"
            );
        });
    }

    /// TREE_FIDELITY D12: a root reached within a module — a directory, or
    /// one file held by its directory — is read where it was judged; one
    /// that leads out of the module is refused; one not there is nothing.
    #[test]
    fn a_root_reached_within_a_module_is_held_where_it_was_judged() {
        let (tmp, src, outside) = tree();
        let within = std::fs::canonicalize(&src).unwrap();
        // One file, held by its directory: exchanged for a link since, it
        // is not read through.
        let file = SourceRoot::reach_within(&src.join("d/f.txt"), &within)
            .unwrap()
            .expect("there");
        assert_eq!(read(file.open_regular(Path::new(""))).unwrap(), b"inside");
        assert!(file.open_regular(Path::new("below")).is_err());
        std::fs::rename(src.join("d/f.txt"), src.join("d/f.saved")).unwrap();
        symlink(outside.join("f.txt"), src.join("d/f.txt")).unwrap();
        let refused = read(file.open_regular(Path::new(""))).unwrap_err();
        assert!(is_through_a_link(&refused), "{refused}");
        // A link out of the module.
        symlink(&outside, src.join("out")).unwrap();
        let out = SourceRoot::reach_within(&src.join("out"), &within).unwrap_err();
        assert_eq!(out.kind(), io::ErrorKind::PermissionDenied);
        // Not there.
        assert!(SourceRoot::reach_within(&src.join("missing"), &within)
            .unwrap()
            .is_none());
        drop(tmp);
    }

    /// TREE_FIDELITY D3 (`tf-5e`): which way the operand was typed is read
    /// from the operand alone — a `/` or `/.` after its last name, or no
    /// last name of its own, is gone through; anything else is the entry
    /// itself (on Unix, whose source carries links). On the wire, the same,
    /// and a module's own root is gone through.
    #[test]
    fn how_the_operand_was_typed_says_whether_its_link_is_followed() {
        for (typed, link) in [
            ("link", RootLink::Itself),
            ("a/b/link", RootLink::Itself),
            ("/abs/link", RootLink::Itself),
            ("link/", RootLink::Followed),
            ("link//", RootLink::Followed),
            ("link/.", RootLink::Followed),
            (".", RootLink::Followed),
            ("..", RootLink::Followed),
            ("a/..", RootLink::Followed),
            ("/", RootLink::Followed),
        ] {
            assert_eq!(RootLink::as_typed(Path::new(typed)), link, "{typed:?}");
        }
        for (wire, link) in [
            ("", RootLink::Followed),
            ("./", RootLink::Followed),
            ("link", RootLink::Itself),
            ("d/link", RootLink::Itself),
            ("d/link/", RootLink::Followed),
        ] {
            assert_eq!(RootLink::of_wire(wire), link, "{wire:?}");
        }
    }

    /// TREE_FIDELITY D3 (`tf-5e`): a root typed as itself is what stands at
    /// its name, looked at and read in the directory that holds it, never
    /// followed — a link to a file outside, to a directory outside, to
    /// nothing: each is a link, holding its target, and nothing it points to
    /// is opened or walked. A directory at the name is the root held and
    /// read beneath, as ever; typed through (`Followed`), a link is followed
    /// as it always was.
    #[test]
    fn a_root_typed_as_itself_is_the_entry_at_its_name_and_never_followed() {
        let (tmp, src, outside) = tree();
        let to_file = outside.join("f.txt");
        symlink(&to_file, tmp.path().join("to-file")).unwrap();
        symlink(&outside, tmp.path().join("to-dir")).unwrap();
        symlink("nothing/here", tmp.path().join("dangling")).unwrap();
        for (name, target) in [
            ("to-file", to_file.as_os_str().as_encoded_bytes().to_vec()),
            ("to-dir", outside.as_os_str().as_encoded_bytes().to_vec()),
            ("dangling", b"nothing/here".to_vec()),
        ] {
            let root = SourceRoot::hold_as_typed(tmp.path().join(name), RootLink::Itself);
            let looked = root.look_at_itself().expect("the operand itself").unwrap();
            assert_eq!(looked.st_mode & libc::S_IFMT, libc::S_IFLNK, "{name}");
            assert_eq!(
                root.read_itself_as_a_link().unwrap().unwrap(),
                target,
                "{name}: what it holds"
            );
            assert!(root.held_directory().is_err(), "{name}: nothing beneath it");
            let read = read(root.open_regular(Path::new("")));
            assert!(
                read.as_ref().is_err_and(is_through_a_link),
                "{name}: nothing is read through it: {read:?}"
            );
        }
        let directory = SourceRoot::hold_as_typed(&src, RootLink::Itself);
        assert!(directory.look_at_itself().is_none());
        assert_eq!(
            read(directory.open_regular(Path::new("d/f.txt"))).unwrap(),
            b"inside"
        );
        let through = SourceRoot::hold_as_typed(tmp.path().join("to-dir"), RootLink::Followed);
        assert!(through.look_at_itself().is_none());
        assert_eq!(
            read(through.open_regular(Path::new("f.txt"))).unwrap(),
            b"SECRET",
            "typed through it, followed"
        );
    }

    /// TREE_FIDELITY D3 (`tf-5e`): a name exchanged between the look at the
    /// operand itself and its read is not followed — a file when it was
    /// looked at, a link out of the tree by the read: refused as a link met,
    /// nothing outside read; a link when it was looked at, a file by the
    /// read: what the link held cannot be read (`EINVAL`), and nothing of
    /// the file is.
    #[test]
    fn a_root_typed_as_itself_exchanged_between_its_look_and_its_read_is_not_followed() {
        let (tmp, _src, outside) = tree();
        let one = tmp.path().join("one");
        std::fs::write(&one, b"inside").unwrap();
        let root = SourceRoot::hold_as_typed(&one, RootLink::Itself);
        let looked = root.look_at_itself().unwrap().unwrap();
        assert_eq!(looked.st_mode & libc::S_IFMT, libc::S_IFREG);
        let (at, target) = (one.clone(), outside.join("f.txt"));
        let _seam = before_each_rooted_read(&one, move |_| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.is_file()) {
                std::fs::remove_file(&at).unwrap();
                symlink(&target, &at).unwrap();
            }
        });
        let refused = read(root.open_regular(Path::new(""))).unwrap_err();
        assert!(is_through_a_link(&refused), "{refused}");
        drop(_seam);

        let link = tmp.path().join("link");
        symlink(outside.join("f.txt"), &link).unwrap();
        let root = SourceRoot::hold_as_typed(&link, RootLink::Itself);
        let looked = root.look_at_itself().unwrap().unwrap();
        assert_eq!(looked.st_mode & libc::S_IFMT, libc::S_IFLNK);
        let at = link.clone();
        let _seam = before_each_rooted_read(&link, move |_| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.file_type().is_symlink()) {
                std::fs::remove_file(&at).unwrap();
                std::fs::write(&at, b"a file now").unwrap();
            }
        });
        let unread = root.read_itself_as_a_link().unwrap().unwrap_err();
        assert_eq!(unread.raw_os_error(), Some(libc::EINVAL), "{unread}");
    }

    /// TREE_FIDELITY D3 (`tf-5e`): a root typed as itself is looked at and
    /// read in the directory that held its name when the root was held, by
    /// descriptor — that directory moved away and another put at its path,
    /// holding a link of the same name to elsewhere, the look and the read
    /// are of the link the root was. By the path again, they were of the
    /// other.
    #[test]
    fn a_root_typed_as_itself_is_looked_at_and_read_in_the_directory_held() {
        let tmp = tempfile::tempdir().unwrap();
        let (here, saved) = (tmp.path().join("here"), tmp.path().join("here.saved"));
        std::fs::create_dir_all(&here).unwrap();
        symlink("first", here.join("link")).unwrap();
        let within = std::fs::canonicalize(tmp.path()).unwrap();
        let held = [
            SourceRoot::hold_as_typed(here.join("link"), RootLink::Itself),
            SourceRoot::reach_within_as(&within.join("here/link"), &within, RootLink::Itself)
                .unwrap()
                .expect("there"),
        ];
        std::fs::rename(&here, &saved).unwrap();
        std::fs::create_dir_all(&here).unwrap();
        std::fs::write(here.join("link"), b"another entry").unwrap();
        for root in &held {
            let looked = root.look_at_itself().unwrap().unwrap();
            assert_eq!(looked.st_mode & libc::S_IFMT, libc::S_IFLNK);
            assert_eq!(root.read_itself_as_a_link().unwrap().unwrap(), b"first");
        }
    }

    /// TREE_FIDELITY D3, D12 (`tf-5e`): a root typed as itself, reached
    /// within a module, is had by its name in the directory that holds it —
    /// that directory must lie in the module; the name is never followed, so
    /// a link there that leads out of the module is the link, held, and
    /// nothing outside is opened through it. Gone through (`Followed`), the
    /// same link is refused as leading out; a name whose directory lies out
    /// of the module is refused; one not there is nothing; a directory
    /// there is held as the directory.
    #[test]
    fn a_root_typed_as_itself_within_a_module_is_held_where_it_stands() {
        let (_tmp, src, outside) = tree();
        let within = std::fs::canonicalize(&src).unwrap();
        symlink(&outside, src.join("out")).unwrap();
        assert_eq!(
            SourceRoot::reach_within(&src.join("out"), &within)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let link = SourceRoot::reach_within_as(&src.join("out"), &within, RootLink::Itself)
            .unwrap()
            .expect("there");
        assert_eq!(
            link.read_itself_as_a_link().unwrap().unwrap(),
            outside.as_os_str().as_encoded_bytes()
        );
        assert!(link.open_regular(Path::new("f.txt")).is_err());
        assert!(read(link.open_regular(Path::new("")))
            .is_err_and(|refused| is_through_a_link(&refused)));
        assert_eq!(
            SourceRoot::reach_within_as(&outside.join("f.txt"), &within, RootLink::Itself)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(
            SourceRoot::reach_within_as(&src.join("missing"), &within, RootLink::Itself)
                .unwrap()
                .is_none()
        );
        let directory = SourceRoot::reach_within_as(&src.join("d"), &within, RootLink::Itself)
            .unwrap()
            .expect("there");
        assert_eq!(
            read(directory.open_regular(Path::new("f.txt"))).unwrap(),
            b"inside"
        );
    }

    /// What is no regular file is refused, as the opener always refused it.
    #[test]
    fn a_fifo_is_refused_without_waiting() {
        let (_tmp, src, _) = tree();
        let fifo = std::ffi::CString::new(src.join("d/pipe").into_os_string().into_encoded_bytes())
            .unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        each_way(|way| {
            let root = SourceRoot::hold(&src);
            let refused = root.open_regular(Path::new("d/pipe")).unwrap_err();
            assert!(!is_through_a_link(&refused), "{way}: {refused}");
            assert!(
                refused.to_string().contains("not a regular file"),
                "{way}: {refused}"
            );
        });
    }
}
