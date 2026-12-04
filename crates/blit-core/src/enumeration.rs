//! The walk of a tree: what a transfer's source sends, what `mirror` keeps
//! at its destination, what `check` compares.
//!
//! TREE_FIDELITY D2 (slice 2): on Unix the walk goes BY DESCRIPTOR. Its
//! root is held — the source a transfer holds (`crate::rooted::SourceRoot`,
//! a daemon's reached within its module), or the root opened when the walk
//! begins — and every directory below it is opened by its NAME in the
//! directory that holds it, never following a link (`O_NOFOLLOW`), each
//! entry looked at by its name there (`crate::held`, the walk `ls`, `find`
//! and `du` read through). What is listed is what lies beneath the held
//! root: a directory exchanged for a link while the tree is walked — the
//! one about to be entered, one above it, twice over — is what it then is,
//! a link, and nothing beneath what it points to is listed. Where it walked
//! by path, the walk went through such a link and listed another tree's
//! names, sizes and times as the source's.
//!
//! A walk holds one descriptor for each level it is in, at most
//! [`WALK_HOLDS`] of them: deeper, the highest level it holds is read to its
//! end into memory and let go (as the path walk lets go of its own), and
//! reached again from the root — a name at a time, never through a link,
//! and only while it is still the directory that was being read — when the
//! walk comes back to it with entries left.
//!
//! Elsewhere (Windows), and wherever links are to be followed
//! ([`FileEnumerator::follow_symlinks`], which nothing in this workspace
//! asks for), the walk goes by path, as it always has. Both walks share
//! every decision below — what is pruned, what is failed and how, what is
//! said — and differ only in how they reach an entry and look at it.

use eyre::{bail, Context, Result};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use walkdir::WalkDir;

use crate::fs_enum::{FileEntry, FileFilter};
use crate::rooted::SourceRoot;

/// Describes the kind of entry returned by the enumerator.
#[derive(Debug, Clone)]
pub enum EntryKind {
    File {
        size: u64,
    },
    Directory,
    Symlink {
        target: Option<PathBuf>,
    },
    /// TREE_FIDELITY D2 (slice 5): a link a walk that carries links gave
    /// ([`FileEnumerator::carrying_links`]) — never followed, never entered —
    /// with what it holds as the system gave it, read in the directory the
    /// walk holds (`readlinkat`): its target's BYTES. And whether it leads
    /// to a directory, where that is known ([`crate::link::points_to_beneath`]).
    Link {
        target: Vec<u8>,
        points_to: crate::generated::LinkPointsTo,
    },
}

/// One non-root WalkDir error suppressed during enumeration.
/// Surfaced via [`EnumerationOutcome`] so destructive follow-ups
/// (mirror-deletion, move) can refuse to act on an incomplete scan.
#[derive(Debug, Clone)]
pub struct SuppressedScanError {
    /// Path from the WalkDir error if it was attached, else
    /// `"<unknown>"`. Best-effort and not necessarily a clean
    /// relative path.
    pub path: String,
    /// IO error kind (PermissionDenied, NotFound, etc.) if the
    /// underlying WalkDir error wrapped one. WalkDir's loop and
    /// recursion errors do not carry an IO kind.
    pub kind: Option<std::io::ErrorKind>,
    /// Human-readable error message from WalkDir.
    pub message: String,
    /// unreadable-dir-exit-0: the entry the error is about, as its path
    /// below the walk's root — exact, never a rendering — when the error
    /// names one there. `None` when it names none: walkdir reports a
    /// listing that failed partway without the directory it was reading.
    pub relative_path: Option<PathBuf>,
    /// What went wrong, for people: the I/O error alone when there is one
    /// (`message` repeats the path, spelled as the walk was given it).
    pub cause: String,
    /// scan-entry-look-ends-run: the error is an entry's own look — its
    /// `lstat`, after a listing that named it — and not a directory's
    /// listing: what the entry is is not known, it is on no manifest, and,
    /// were it a directory, nothing below it was seen. A fact of where the
    /// error arose, never read from `message`.
    pub of_entry: bool,
}

impl SuppressedScanError {
    /// scan-entry-look-ends-run: `rel`'s own look (at `path`) failed.
    fn look_failed(
        rel: &Path,
        path: &Path,
        kind: Option<std::io::ErrorKind>,
        error: String,
    ) -> Self {
        Self {
            path: path.display().to_string(),
            kind,
            message: format!("{}: {error}", path.display()),
            relative_path: Some(rel.to_path_buf()),
            cause: error,
            of_entry: true,
        }
    }
}

/// Outcome of a [`FileEnumerator::enumerate_local_streaming_capturing`]
/// run. `suppressed_errors` is empty on a fully clean walk; non-empty
/// means at least one subtree was skipped (most commonly because of
/// EACCES / ENOENT during traversal). Callers must NOT use the
/// resulting header set to drive destructive destination work
/// without first inspecting this field.
#[derive(Debug, Default, Clone)]
pub struct EnumerationOutcome {
    pub suppressed_errors: Vec<SuppressedScanError>,
    /// cr-r49-4: each entry a retry's list reads again
    /// (`FileFilter::files_from_unread`) that this walk looked at — a
    /// directory it came to, a file whose look it took — whether or not the
    /// rules then took it. A directory's own listing was read whole unless
    /// one of `suppressed_errors` names it; what lies below it is accounted
    /// for by its own entries. Empty on any other walk.
    pub reread_seen: Vec<PathBuf>,
}

/// cr-g3fix6-2: the entries a source walk pruned because an exclude named
/// them — one relative path per pruned directory (never opened, so nothing
/// below it is listed) and one per pruned file or symlink, in POSIX form,
/// spelled as the source stores it. A mirror that deletes only within its
/// filter's scope sends them to its destination, whose deletion pass keeps
/// the entry its own filesystem pairs with each spelling (`aSS` for `aß`
/// on APFS, NFC `É` for an NFD `é`) — a pairing no reading of the
/// exclude's text can reproduce. Recorded by a walk whose filter carries
/// it ([`FileFilter`]'s `pruned`); the session attaches one to the exclude
/// rules alone (`FilteredSource::recording_pruned`), so every path in it
/// is one an exclude left out. A name that is not valid UTF-8 is not
/// recorded: the destination resolves a path by its text.
#[derive(Debug, Default)]
pub struct PrunedPaths(parking_lot::Mutex<Vec<String>>);

impl PrunedPaths {
    /// Record `rel`, a path below the walk's root.
    pub(crate) fn record(&self, rel: &Path) {
        if rel.as_os_str().is_empty() || crate::raw_name::raw_relative_bytes(rel).is_some() {
            return;
        }
        self.0
            .lock()
            .push(crate::path_posix::relative_path_to_posix(rel));
    }

    /// Every path recorded so far, leaving none behind.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock())
    }
}

/// What a look at an entry found — the entry itself, a link being a link,
/// never what one points to: what a walk tells of each entry it gives.
///
/// TREE_FIDELITY D2 (slice 2): made from the look the walk took — on Unix
/// by the entry's name in the directory the walk holds (`fstatat`), which
/// the standard library's `Metadata` cannot be made from; elsewhere, and
/// from any `Metadata`, by [`EntryMetadata::from`]. It holds what the
/// walk's readers take of a look — its length, when it was written, its
/// mode, and on Unix which file it is, how many names it has and when it
/// last changed — each as the standard library reads it from the same
/// look, so a fact is the same whichever way it was looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMetadata {
    kind: LookedKind,
    len: u64,
    /// `None` where the look's time is no time the system can hold — as
    /// `Metadata::modified` is an error then.
    modified: Option<SystemTime>,
    /// The mode, whole (type and permission bits), as
    /// `PermissionsExt::mode` gives it; 0 off Unix
    /// ([`crate::wire_metadata::permissions_mode`]).
    mode: u32,
    #[cfg(unix)]
    unix: UnixLook,
}

/// What a look says an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookedKind {
    File,
    Directory,
    Symlink,
    /// A FIFO, a socket, a device: nothing a walk gives.
    Other,
}

/// Which file a Unix look found, how many names it has, and when it last
/// changed — `MetadataExt`'s `dev`, `ino`, `nlink`, `ctime`, `ctime_nsec`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnixLook {
    dev: u64,
    ino: u64,
    nlink: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl From<&std::fs::Metadata> for EntryMetadata {
    fn from(metadata: &std::fs::Metadata) -> Self {
        let kind = metadata.file_type();
        Self {
            kind: if kind.is_symlink() {
                LookedKind::Symlink
            } else if kind.is_dir() {
                LookedKind::Directory
            } else if kind.is_file() {
                LookedKind::File
            } else {
                LookedKind::Other
            },
            len: metadata.len(),
            modified: metadata.modified().ok(),
            mode: crate::wire_metadata::permissions_mode(metadata),
            #[cfg(unix)]
            unix: {
                use std::os::unix::fs::MetadataExt as _;
                UnixLook {
                    dev: metadata.dev(),
                    ino: metadata.ino(),
                    nlink: metadata.nlink(),
                    ctime: metadata.ctime(),
                    ctime_nsec: metadata.ctime_nsec(),
                }
            },
        }
    }
}

impl EntryMetadata {
    /// The look the system filled in (Unix), read as the standard library
    /// reads its own: the same casts, and a time made only from a second
    /// and a nanosecond the system can hold.
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    pub(crate) fn of_stat(found: &crate::held::Stat) -> Self {
        let mode = found.st_mode as u32;
        Self {
            kind: match mode & (libc::S_IFMT as u32) {
                kind if kind == libc::S_IFREG as u32 => LookedKind::File,
                kind if kind == libc::S_IFDIR as u32 => LookedKind::Directory,
                kind if kind == libc::S_IFLNK as u32 => LookedKind::Symlink,
                _ => LookedKind::Other,
            },
            len: found.st_size as u64,
            modified: system_time(found.st_mtime as i64, found.st_mtime_nsec as i64),
            mode,
            unix: UnixLook {
                dev: found.st_dev as u64,
                ino: found.st_ino as u64,
                nlink: found.st_nlink as u64,
                ctime: found.st_ctime as i64,
                ctime_nsec: found.st_ctime_nsec as i64,
            },
        }
    }

    /// Its length in bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// When it was last written — an error, as `Metadata::modified` is,
    /// where the look holds no time the system can hold.
    pub fn modified(&self) -> io::Result<SystemTime> {
        self.modified.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the entry's time is no time this system can hold",
            )
        })
    }

    /// That time in whole seconds, as a manifest header carries it
    /// ([`crate::wire_metadata::mtime_seconds`]).
    pub fn mtime_seconds(&self) -> Option<i64> {
        self.modified.map(crate::wire_metadata::unix_seconds)
    }

    /// Its mode as a manifest header carries it
    /// ([`crate::wire_metadata::permissions_mode`]): the whole mode on
    /// Unix, 0 elsewhere.
    pub fn permissions_mode(&self) -> u32 {
        self.mode
    }

    pub fn is_dir(&self) -> bool {
        self.kind == LookedKind::Directory
    }

    pub fn is_file(&self) -> bool {
        self.kind == LookedKind::File
    }

    pub fn is_symlink(&self) -> bool {
        self.kind == LookedKind::Symlink
    }

    /// The mode, whole (`MetadataExt::mode`).
    #[cfg(unix)]
    pub fn mode(&self) -> u32 {
        self.mode
    }

    /// The device it is on (`MetadataExt::dev`).
    #[cfg(unix)]
    pub fn dev(&self) -> u64 {
        self.unix.dev
    }

    /// Its number there (`MetadataExt::ino`).
    #[cfg(unix)]
    pub fn ino(&self) -> u64 {
        self.unix.ino
    }

    /// How many names it has (`MetadataExt::nlink`).
    #[cfg(unix)]
    pub fn nlink(&self) -> u64 {
        self.unix.nlink
    }

    /// When it last changed in any way, in whole seconds
    /// (`MetadataExt::ctime`).
    #[cfg(unix)]
    pub fn ctime(&self) -> i64 {
        self.unix.ctime
    }

    /// The nanoseconds of that second (`MetadataExt::ctime_nsec`).
    #[cfg(unix)]
    pub fn ctime_nsec(&self) -> i64 {
        self.unix.ctime_nsec
    }

    #[cfg(unix)]
    fn looked_kind(&self) -> LookedKind {
        self.kind
    }
}

/// The moment `seconds` and `nanos` after 1970 name, as the standard
/// library makes one of a look's time (`SystemTime::new`): `None` where the
/// nanoseconds are no fraction of a second, or the moment is none the
/// system can hold.
#[cfg(unix)]
fn system_time(seconds: i64, nanos: i64) -> Option<SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    if !(0..1_000_000_000).contains(&nanos) {
        return None;
    }
    let whole = if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds.unsigned_abs()))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))?
    };
    whole.checked_add(Duration::from_nanos(nanos as u64))
}

/// Result of filesystem enumeration. `absolute_path` is the full path on disk,
/// `relative_path` is the path relative to the enumeration root, and
/// `metadata` is what the walk's look at the entry itself found — never
/// what a link points to ([`EntryMetadata`]).
#[derive(Debug, Clone)]
pub struct EnumeratedEntry {
    pub absolute_path: PathBuf,
    pub relative_path: PathBuf,
    pub metadata: EntryMetadata,
    pub kind: EntryKind,
}

/// At most this many directories one walk holds open at once, beside its
/// root: the path walk's own bound (`walkdir`'s `max_open`), so a walk takes
/// no more of the process's descriptors than it did. Past it, the highest
/// level held is read to its end and let go, and reached again from the
/// root when the walk comes back to it with entries left
/// ([`FileEnumerator`]'s walk by descriptor).
pub const WALK_HOLDS: usize = 10;

/// TREE_FIDELITY D4 (slice 3): what a walk knows of a directory as it LEAVES
/// it — told once for each directory it gave (and for its root, where that
/// is a directory), after everything beneath it: whether its listing named
/// nothing at all, and whether it was read whole.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DirectoryLeft<'a> {
    /// The directory, below the walk's root (empty for the root).
    pub(crate) rel: &'a Path,
    /// It was read whole and its listing named no entry: nothing at all
    /// stands in it, of any kind — what the walk leaves out (an excluded
    /// name, a link, what is no file) counts as standing there. Never said
    /// of one not read whole, of which it is not known.
    pub(crate) physically_empty: bool,
    /// Its listing was read to its end: it was entered, and nothing of its
    /// listing failed.
    pub(crate) read_whole: bool,
}

/// TREE_FIDELITY D4 (slice 3): the ONE rule of which directories a walk
/// carries, decided as the walk leaves each ([`DirectoryLeft`]) — a scan's
/// manifest and `check` ask it alike. A directory is carried when something
/// carried lies beneath it, or when the run selects it by itself
/// ([`FileFilter::takes_directory`]: one physically empty that no exclude
/// took, or one a list names); one that could not be read whole is neither
/// — it is the walk's reported failure. The walk's own root is the first
/// directory it is in, and is decided last.
#[derive(Debug)]
pub(crate) struct CarriedDirectories {
    /// The directories the walk is in, the root first, each with whether
    /// something carried lies beneath it yet.
    open: Vec<(PathBuf, bool)>,
}

impl Default for CarriedDirectories {
    fn default() -> Self {
        Self {
            open: vec![(PathBuf::new(), false)],
        }
    }
}

impl CarriedDirectories {
    /// The walk gave the directory `rel`, and is in it.
    pub(crate) fn entered(&mut self, rel: &Path) {
        self.open.push((rel.to_path_buf(), false));
    }

    /// An entry carried lies in the directory the walk is in.
    pub(crate) fn carried_here(&mut self) {
        if let Some((_, below)) = self.open.last_mut() {
            *below = true;
        }
    }

    /// The walk left a directory: whether it is carried, by `rules` — and so
    /// is the one it is in, where something carried lies beneath it.
    pub(crate) fn left(&mut self, left: DirectoryLeft<'_>, rules: &FileFilter) -> bool {
        let Some((rel, below)) = self.open.pop() else {
            return false;
        };
        debug_assert_eq!(rel.as_path(), left.rel, "the walk leaves what it entered");
        let carried =
            left.read_whole && (below || rules.takes_directory(left.rel, left.physically_empty));
        if carried || below {
            self.carried_here();
        }
        carried
    }
}

/// Unified filesystem enumerator used by both local and remote paths. The
/// enumerator honours the same filtering logic as the CLI and can be configured
/// to follow symlinks or include them as standalone entries.
#[derive(Debug, Clone)]
pub struct FileEnumerator {
    filter: FileFilter,
    follow_symlinks: bool,
    include_symlinks: bool,
    excluded_subtree: Option<PathBuf>,
    /// The name a root that is ONE FILE is filtered under, when it is not
    /// that file's own ([`Self::answering_to`]).
    root_file_name: Option<std::ffi::OsString>,
    /// TREE_FIDELITY D9 (slice 4): where the walk records each entry below
    /// its root that it does not carry — a link it does not give, a FIFO, a
    /// socket, a device — and the run selects by name
    /// ([`Self::passing_over`]). `None`: passed over in silence, as every
    /// walk but a transfer's source's.
    passed_over: Option<std::sync::Arc<crate::not_carried::PassedOver>>,
    /// TREE_FIDELITY D2 (slice 5): the walk gives each link below its root
    /// that the run selects by its name as a link's entry
    /// ([`EntryKind::Link`]) — on Unix; a Windows walk records its links as
    /// not carried, as before ([`Self::carrying_links`]).
    carries_links: bool,
    /// How many directories the walk by descriptor holds at most: the
    /// guards' own bound.
    #[cfg(all(test, unix))]
    holds: Option<usize>,
}

impl FileEnumerator {
    pub fn new(filter: FileFilter) -> Self {
        Self {
            filter,
            follow_symlinks: false,
            include_symlinks: false,
            excluded_subtree: None,
            root_file_name: None,
            passed_over: None,
            carries_links: false,
            #[cfg(all(test, unix))]
            holds: None,
        }
    }

    /// TREE_FIDELITY D2 (slice 5): the walk gives every link below its root
    /// that the run selects by its name (D4: as a file's name is read; sizes
    /// and ages take none) as the link it is ([`EntryKind::Link`]): never
    /// followed, never entered, its target read in the directory the walk
    /// holds. On Unix only: a Windows walk records a link — a junction among
    /// them — as not carried, as before (nothing Windows-specific is written
    /// that cannot be run here). A link to a directory is never entered,
    /// carried or not.
    pub fn carrying_links(mut self, carry: bool) -> Self {
        self.carries_links = carry;
        self
    }

    /// Whether this walk gives links as links ([`Self::carrying_links`]).
    fn gives_links(&self) -> bool {
        cfg!(unix) && self.carries_links && !self.follow_symlinks
    }

    /// TREE_FIDELITY D9 (slice 4): the walk records, in `record`, each entry
    /// below its root it does not carry that the run selects by its name —
    /// by the entry's kind as the walk's own look found it, at no cost of a
    /// system call: a listing's type where it gives one, else the look the
    /// walk takes of every entry it cannot type.
    pub(crate) fn passing_over(
        mut self,
        record: Option<std::sync::Arc<crate::not_carried::PassedOver>>,
    ) -> Self {
        self.passed_over = record;
        self
    }

    /// A root that is one file is filtered under `name` and not under its
    /// own (cr-ecm10-4). A copy of `Report.txt` to `Saved.bin` is one
    /// entry, which a list and every pattern know as `Report.txt`: the
    /// destination file is that same entry, whatever it is called on
    /// disk, and has to be asked about by that name or `check` looks for
    /// `Saved.bin` in a list that names `Report.txt`. `None`: its own
    /// name. A root that is a directory is not affected.
    pub fn answering_to(mut self, name: Option<std::ffi::OsString>) -> Self {
        self.root_file_name = name;
        self
    }

    /// Exclude a relative subtree (such as a nested destination directory)
    /// from traversal without recording it as a user `--exclude` in
    /// `pruned_paths`.
    pub fn with_excluded_subtree(mut self, excluded_subtree: Option<PathBuf>) -> Self {
        self.excluded_subtree = excluded_subtree.filter(|p| !p.as_os_str().is_empty());
        self
    }

    /// Configure whether symlinks should be followed during traversal.
    ///
    /// TREE_FIDELITY D2: a walk that follows links goes by PATH, on every
    /// system — the walk by descriptor never follows one. Nothing in this
    /// workspace asks for it.
    pub fn follow_symlinks(mut self, follow: bool) -> Self {
        self.follow_symlinks = follow;
        self
    }

    /// Configure whether symlinks should be returned as entries. When combined
    /// with `follow_symlinks`, only one of these should typically be enabled.
    pub fn include_symlinks(mut self, include: bool) -> Self {
        self.include_symlinks = include;
        self
    }

    /// The guards' bound on the directories a walk by descriptor holds.
    #[cfg(all(test, unix))]
    pub(crate) fn holding_at_most(mut self, holds: usize) -> Self {
        self.holds = Some(holds.max(2));
        self
    }

    #[cfg(unix)]
    fn holds(&self) -> usize {
        #[cfg(all(test, unix))]
        if let Some(holds) = self.holds {
            return holds;
        }
        WALK_HOLDS
    }

    /// Enumerate local filesystem entries beneath `root`, applying the
    /// configured filters.
    ///
    /// **Drops suppressed errors.** This is the convenience entry
    /// point for callers that already accept best-effort
    /// enumeration semantics. Anything destructive — mirror-delete,
    /// move-then-delete-source, or the daemon-side delete-list
    /// generation in pull_sync — MUST use
    /// [`enumerate_local_capturing`] instead and refuse the
    /// destructive follow-up when the outcome reports suppressed
    /// errors.
    pub fn enumerate_local(&self, root: &Path) -> Result<Vec<EnumeratedEntry>> {
        let (results, _outcome) = self.enumerate_local_capturing(root)?;
        Ok(results)
    }

    /// Same as [`enumerate_local`] but returns the
    /// [`EnumerationOutcome`] alongside the entries so destructive
    /// callers can detect an incomplete scan. R47-F3 closes the
    /// gap where `collect_pull_entries_with_checksums` (daemon
    /// pull_sync) used `enumerate_local` and then drove a
    /// delete-list build off the partial header set — an
    /// unreadable source subtree would translate into the matching
    /// client subtree being deleted.
    pub fn enumerate_local_capturing(
        &self,
        root: &Path,
    ) -> Result<(Vec<EnumeratedEntry>, EnumerationOutcome)> {
        let mut results = Vec::new();
        let outcome = self.enumerate_local_streaming_capturing(root, |entry| {
            results.push(entry);
            Ok(())
        })?;
        Ok((results, outcome))
    }

    /// TREE_FIDELITY D11 (slice 3): [`Self::enumerate_local_capturing`],
    /// and the directories the walk carries by the one rule a transfer's
    /// scan follows ([`CarriedDirectories`]) — its own root among them
    /// (the empty path) where it is carried. For `check`, which compares
    /// a directory by its presence.
    pub fn enumerate_carrying(
        &self,
        root: &Path,
    ) -> Result<(Vec<EnumeratedEntry>, EnumerationOutcome, Vec<PathBuf>)> {
        let entries = std::cell::RefCell::new(Vec::new());
        let decisions = std::cell::RefCell::new(CarriedDirectories::default());
        let carried = std::cell::RefCell::new(Vec::new());
        let outcome = self.walk_leaving(
            root,
            None,
            |entry, _| {
                match entry.kind {
                    EntryKind::Directory => decisions.borrow_mut().entered(&entry.relative_path),
                    EntryKind::File { .. } | EntryKind::Link { .. } => {
                        decisions.borrow_mut().carried_here()
                    }
                    EntryKind::Symlink { .. } => {}
                }
                entries.borrow_mut().push(entry);
                Ok(())
            },
            |left| {
                if decisions.borrow_mut().left(left, &self.filter) {
                    carried.borrow_mut().push(left.rel.to_path_buf());
                }
                Ok(())
            },
        )?;
        Ok((entries.into_inner(), outcome, carried.into_inner()))
    }

    /// LIST_JOBS (`check --files-from`): [`Self::enumerate_carrying`] of a
    /// list's selection — its entries alone, each reached beneath `root` as
    /// what it was ([`Self::walk_selection`]); one that is not that is told to
    /// `skipped`. The root is held as `link` says (TREE_FIDELITY D3,
    /// `tf-5e`): [`crate::rooted::RootLink::Itself`], a link at it is the
    /// root's one entry, never followed.
    pub fn enumerate_selection_carrying(
        &self,
        root: &Path,
        link: crate::rooted::RootLink,
        entries: &[crate::list_jobs::RunEntry],
        skipped: &mut dyn FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
    ) -> Result<(Vec<EnumeratedEntry>, EnumerationOutcome, Vec<PathBuf>)> {
        let found = std::cell::RefCell::new(Vec::new());
        let decisions = std::cell::RefCell::new(CarriedDirectories::default());
        let carried = std::cell::RefCell::new(Vec::new());
        let held = SourceRoot::hold_as_typed(root, link);
        let outcome = self.walk_selection(
            root,
            Some(&held),
            entries,
            skipped,
            |entry, _| {
                match entry.kind {
                    EntryKind::Directory => decisions.borrow_mut().entered(&entry.relative_path),
                    EntryKind::File { .. } | EntryKind::Link { .. } => {
                        decisions.borrow_mut().carried_here()
                    }
                    EntryKind::Symlink { .. } => {}
                }
                found.borrow_mut().push(entry);
                Ok(())
            },
            |left| {
                if decisions.borrow_mut().left(left, &self.filter) {
                    carried.borrow_mut().push(left.rel.to_path_buf());
                }
                Ok(())
            },
        )?;
        Ok((found.into_inner(), outcome, carried.into_inner()))
    }

    /// Enumerate entries and invoke `visit` for each discovered item.
    ///
    /// **Suppressed errors**: non-root WalkDir errors (e.g.
    /// permission-denied on a child directory) are silently
    /// skipped to keep the scan resilient. Callers that need to
    /// know about these — most importantly anything driving
    /// mirror-deletion, where "not seen during scan" must NOT mean
    /// "delete from destination" — must use
    /// [`enumerate_local_streaming_capturing`] instead, which
    /// surfaces the suppressed paths so the caller can refuse
    /// destructive follow-up work.
    pub fn enumerate_local_streaming<F>(&self, root: &Path, visit: F) -> Result<()>
    where
        F: FnMut(EnumeratedEntry) -> Result<()>,
    {
        let outcome = self.enumerate_local_streaming_capturing(root, visit)?;
        // Drop the captured errors — any caller using this entry
        // point has already opted into "best-effort" semantics.
        let _ = outcome;
        Ok(())
    }

    /// Same as [`enumerate_local_streaming`] but returns an
    /// [`EnumerationOutcome`] enumerating any non-root errors that
    /// were suppressed during the walk. R46-F2 (data-loss): any
    /// caller that uses the resulting headers to drive
    /// destructive behavior on the *destination* (mirror-delete,
    /// move-then-delete-source) MUST inspect
    /// `outcome.suppressed_errors` and either refuse to delete or
    /// fail the operation — otherwise an unreadable source
    /// subtree would silently translate into the destination
    /// subtree being deleted.
    ///
    /// TREE_FIDELITY D2: on Unix the root is held when the walk begins
    /// (a link at it followed, once) and walked by descriptor beneath it.
    pub fn enumerate_local_streaming_capturing<F>(
        &self,
        root: &Path,
        mut visit: F,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry) -> Result<()>,
    {
        self.walk(root, None, |entry, _| visit(entry))
    }

    /// TREE_FIDELITY D2 (slice 2): the walk of `root` — on Unix beneath
    /// `held`, the root the caller holds (a transfer's source, a daemon's
    /// reached within its module), or the root held now — each entry given
    /// with the way to open it where the walk found it
    /// ([`EntryOpener`]).
    pub(crate) fn walk<F>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        visit: F,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
    {
        self.walk_leaving(root, held, visit, |_| Ok(()))
    }

    /// TREE_FIDELITY D4 (slice 3): [`Self::walk`], telling `leave` of each
    /// directory the walk is done with ([`DirectoryLeft`]) — every one it
    /// gave, after everything beneath it, and the root last where the root
    /// is a directory — so that what is carried of a directory can be
    /// decided when the walk leaves it.
    pub(crate) fn walk_leaving<F, L>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        visit: F,
        leave: L,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        #[cfg(unix)]
        if !self.follow_symlinks && !walked_by_path_in_tests(root) {
            return self.walk_held(root, held, visit, leave);
        }
        self.walk_by_path(root, held, visit, leave)
    }

    /// The walk by path: Windows' walk, and every system's where links are
    /// followed (TREE_FIDELITY D2: on Unix, otherwise, the walk is by
    /// descriptor — [`Self::walk_held`]).
    fn walk_by_path<F, L>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        visit: F,
        mut leave: L,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        if !root.exists() {
            bail!("enumeration root does not exist: {}", root.display());
        }

        let mut walk = Walk::new(self, root, visit);
        self.walk_by_path_below(&mut walk, root, held, Path::new(""), &mut leave)?;
        Ok(walk.outcome)
    }

    /// The walk by path of `root`, or (LIST_JOBS "Running") of the listed
    /// folder `start` below it, which the caller has given already: what is
    /// below it is named by its path below `root`.
    fn walk_by_path_below<F, L>(
        &self,
        walk: &mut Walk<'_, F>,
        root: &Path,
        held: Option<&SourceRoot>,
        start: &Path,
        leave: &mut L,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        // TREE_FIDELITY D2 (slice 5): where links are given as links (Unix;
        // this walk runs there only where a guard asks it to), the root held
        // for what each one leads to, as the walk by descriptor holds it.
        #[cfg(unix)]
        let root_held = if self.gives_links() {
            fs::File::open(root).ok()
        } else {
            None
        };

        // `root` itself, never `root/`: a root that is one file is no
        // directory to be read through.
        let from = if start.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(start)
        };
        let mut walker = WalkDir::new(from)
            .follow_links(self.follow_symlinks)
            .into_iter();

        // TREE_FIDELITY D4 (slice 3): the directories the walk is in, by
        // their depth, each left once the walk gives an entry no deeper.
        let mut open: Vec<PathOpen> = Vec::new();
        let mut leave_to = |open: &mut Vec<PathOpen>, depth: usize| -> Result<()> {
            while open.last().is_some_and(|dir| dir.depth >= depth) {
                let done = open.pop().expect("just looked");
                leave(DirectoryLeft {
                    rel: &done.rel,
                    physically_empty: !done.listed && done.whole,
                    read_whole: done.whole,
                })?;
            }
            Ok(())
        };

        while let Some(next) = walker.next() {
            let entry = match next {
                Ok(e) => e,
                Err(err) => {
                    if err.depth() == 0 {
                        return Err(err.into());
                    }
                    // TREE_FIDELITY D4: a directory whose listing could not
                    // be read is not read whole; an entry of one that could
                    // not be looked at stands in it.
                    match err.path() {
                        Some(at) if open.iter().any(|dir| dir.path == at) => {
                            if let Some(dir) = open.iter_mut().rev().find(|dir| dir.path == at) {
                                dir.whole = false;
                            }
                        }
                        Some(_) => {
                            leave_to(&mut open, err.depth())?;
                            if let Some(dir) = open.last_mut() {
                                dir.listed = true;
                            }
                        }
                        None => {
                            if let Some(dir) = open.last_mut() {
                                dir.whole = false;
                            }
                        }
                    }
                    // Non-root walkdir error: capture it so callers
                    // that drive destructive work can detect the
                    // incomplete scan. Pre-R46-F2 this `continue`
                    // silently dropped permission-denied
                    // subdirectories, and a follow-up
                    // mirror-deletion would treat the unscanned
                    // subtree as "absent at source" and delete the
                    // corresponding destination subtree.
                    let shown = err
                        .path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    let relative_path = err
                        .path()
                        .and_then(|at| at.strip_prefix(root).ok())
                        .filter(|below| !below.as_os_str().is_empty())
                        .map(Path::to_path_buf);
                    let cause = Unlooked {
                        kind: err.io_error().map(io::Error::kind),
                        cause: err
                            .io_error()
                            .map_or_else(|| err.to_string(), ToString::to_string),
                    };
                    walk.unread(relative_path, shown, err.to_string(), cause);
                    continue;
                }
            };

            let path = entry.path();

            if entry.depth() == 0 && !start.as_os_str().is_empty() {
                // LIST_JOBS "Running": a listed folder, given by the caller
                // already, is walked beneath and left last.
                open.push(PathOpen::of(0, start.to_path_buf(), path.to_path_buf()));
                continue;
            }
            if entry.depth() == 0 {
                // If the root is itself a regular file (not a directory),
                // emit it as an entry — otherwise single-file sources get
                // silently dropped. Directory roots are still skipped to
                // avoid emitting the root as a child of itself.
                if entry.file_type().is_file() {
                    let metadata = entry
                        .metadata()
                        .with_context(|| format!("stat file root {}", path.display()))?;
                    let opener = match held {
                        Some(held) => EntryOpener::root(held),
                        None => EntryOpener::by_path(),
                    };
                    walk.root_file(path, EntryMetadata::from(&metadata), &opener)?;
                } else if entry.file_type().is_dir()
                    || fs::metadata(path).is_ok_and(|found| found.is_dir())
                {
                    // A directory — or a link to one, which walkdir follows
                    // at the root — is walked beneath, and left last.
                    open.push(PathOpen::of(0, PathBuf::new(), path.to_path_buf()));
                }
                continue;
            }

            // TREE_FIDELITY D4: every directory no shallower than this entry
            // is done; the one it is in holds something.
            leave_to(&mut open, entry.depth())?;
            if let Some(dir) = open.last_mut() {
                dir.listed = true;
            }

            let rel = relative_path(root, path);
            if walk.in_excluded_subtree(&rel) {
                if entry.file_type().is_dir() {
                    walker.skip_current_dir();
                }
                continue;
            }

            let opener = EntryOpener::by_path();
            let look = || {
                entry
                    .metadata()
                    .map(|metadata| EntryMetadata::from(&metadata))
                    .map_err(Unlooked::of_walk)
            };
            if entry.file_type().is_dir() {
                if walk.directory(rel.clone(), path.to_path_buf(), look, &opener)? {
                    open.push(PathOpen::of(entry.depth(), rel, path.to_path_buf()));
                } else {
                    walker.skip_current_dir();
                }
            } else if entry.file_type().is_file() {
                walk.file(rel, path.to_path_buf(), look, &opener)?;
            } else if entry.file_type().is_symlink() && self.gives_links() {
                // TREE_FIDELITY D2 (slice 5): a link, as the link it is — its
                // target read by its path here, as this walk reads every
                // entry (the walk by descriptor reads it where it stands).
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt as _;
                    let held = root_held
                        .as_ref()
                        .map(std::os::unix::io::AsRawFd::as_raw_fd);
                    walk.link(
                        rel,
                        path.to_path_buf(),
                        || {
                            fs::symlink_metadata(path)
                                .map(|metadata| EntryMetadata::from(&metadata))
                                .map_err(Unlooked::from)
                        },
                        || fs::read_link(path).map(|target| target.into_os_string().into_vec()),
                        |parent, target| match held {
                            Some(root) => crate::link::points_to_beneath(root, parent, target),
                            None => crate::generated::LinkPointsTo::NotKnown,
                        },
                        &opener,
                    )?;
                }
            } else if entry.file_type().is_symlink() && self.include_symlinks {
                if self.follow_symlinks {
                    continue;
                }
                walk.symlink(
                    rel,
                    path.to_path_buf(),
                    || {
                        fs::symlink_metadata(path)
                            .map(|metadata| EntryMetadata::from(&metadata))
                            .map_err(Unlooked::from)
                    },
                    || fs::read_link(path).ok(),
                    &opener,
                )?;
            } else if let Some(kind) = crate::not_carried::NotCarriedKind::of_listed(
                crate::listing::Kind::of(entry.file_type()),
            ) {
                // TREE_FIDELITY D9 (slice 4): what is neither file nor
                // directory is not carried — a link, a FIFO, a socket, a
                // device; on Windows any reparse point the system reads as
                // a link, a junction among them — and is said, by the type
                // the listing gave.
                walk.passed_over(rel, path, kind);
            }
        }
        leave_to(&mut open, 0)?;

        Ok(())
    }

    /// TREE_FIDELITY D2 (slice 2): the walk by descriptor (Unix) — see the
    /// module. Gives what the walk by path gives, in the same order — a
    /// directory before what is in it, each directory's entries as its
    /// listing gives them, the root never — wherever nothing is exchanged
    /// while it walks.
    #[cfg(unix)]
    fn walk_held<F, L>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        visit: F,
        mut leave: L,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        use crate::held::Directory;
        use std::collections::VecDeque;

        let owned;
        let rooted = match held {
            Some(held) => held,
            None => {
                owned = SourceRoot::hold(root);
                &owned
            }
        };
        let mut walk = Walk::new(self, root, visit);

        // The root, as typed: a directory — or a link to one, followed once
        // — is held, and walked beneath. Anything else is looked at by its
        // path, as the walk by path looks at it.
        let root_fd = match rooted.held_directory() {
            Ok(fd) => fd,
            // TREE_FIDELITY D3 (`tf-5e`): the operand itself, no directory —
            // looked at, and a link's target read, by its name in the
            // directory that holds it, never followed.
            Err(_) if rooted.look_at_itself().is_some() => {
                self.walk_the_operand_itself(root, rooted, &mut walk)?;
                return Ok(walk.outcome);
            }
            Err(not_held) => {
                if !root.exists() {
                    bail!("enumeration root does not exist: {}", root.display());
                }
                let found =
                    fs::symlink_metadata(root).map_err(|error| RootUnread::at(root, error))?;
                let kind = found.file_type();
                if kind.is_file() {
                    walk.root_file(
                        root,
                        EntryMetadata::from(&found),
                        &EntryOpener::root(rooted),
                    )?;
                    return Ok(walk.outcome);
                }
                let a_directory = kind.is_dir()
                    || (kind.is_symlink()
                        && fs::metadata(root)
                            .map_err(|error| RootUnread::at(root, error))?
                            .is_dir());
                if a_directory {
                    return Err(RootUnread::at(root, not_held).into());
                }
                // A link to what is no directory, or what is no file: the
                // walk gives nothing, as ever.
                return Ok(walk.outcome);
            }
        };

        let listing = Directory::of_held_root(root_fd, root.to_path_buf())
            .map_err(|error| RootUnread::at(root, error))?;
        self.walk_held_below(
            &mut walk,
            root_fd,
            root_fd,
            Frame {
                rel: PathBuf::new(),
                path: root.to_path_buf(),
                open: Some(listing),
                reading: true,
                rest: VecDeque::new(),
                identity: None,
                listed: false,
                whole: true,
            },
            &mut leave,
        )?;
        Ok(walk.outcome)
    }

    /// The walk by descriptor below `first` — the root's own frame, or
    /// (LIST_JOBS "Running") a listed folder's, reached beneath the root
    /// and held as `base`: every directory below it entered in the one
    /// above, never through a link, and reached again from `base` when it
    /// was let go. `root` is the source's root, held, for what a link leads
    /// to beneath it.
    #[cfg(unix)]
    fn walk_held_below<F, L>(
        &self,
        walk: &mut Walk<'_, F>,
        root_fd: std::os::unix::io::RawFd,
        base: std::os::unix::io::RawFd,
        first: Frame,
        leave: &mut L,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        use crate::held::Directory;
        use crate::listing::Kind;
        use std::collections::VecDeque;

        let holds = self.holds();
        let mut frames = vec![first];

        let mut open = 1usize;

        // Room for one more: the highest level held let go, where the walk
        // holds its bound already. Never `below` itself, which is in use.
        let make_room = |frames: &mut Vec<Frame>, open: &mut usize, below: usize| {
            if *open < holds {
                return;
            }
            if let Some(oldest) = frames[..below]
                .iter_mut()
                .find(|frame| frame.open.is_some())
            {
                oldest.let_go();
                *open -= 1;
            }
        };

        while let Some(at) = frames.len().checked_sub(1) {
            let frame = &mut frames[at];
            let next = if frame.reading {
                frame.open.as_mut().and_then(Directory::next_entry)
            } else {
                frame.rest.pop_front()
            };
            let Some(next) = next else {
                if let Some(done) = frames.pop() {
                    if done.open.is_some() {
                        open -= 1;
                    }
                    leave(done.left())?;
                }
                continue;
            };
            let listed = match next {
                Ok(listed) => listed,
                Err(error) => {
                    // A listing that failed partway: said without the
                    // directory it was reading, as the walk by path says it.
                    // TREE_FIDELITY D4: that directory was not read whole.
                    frames[at].whole = false;
                    let message = error.to_string();
                    walk.unread(None, "<unknown>".to_string(), message, error.into());
                    continue;
                }
            };
            // TREE_FIDELITY D4: something stands in it.
            frames[at].listed = true;

            // The directory the entry is in, held — reached again from the
            // root if it was let go, and only while it is still the one that
            // was being read.
            if frames[at].open.is_none() {
                let reached = reach_again(base, &mut frames, at, holds);
                open = frames.iter().filter(|frame| frame.open.is_some()).count();
                if let Err(error) = reached {
                    let frame = &frames[at];
                    let rel = (!frame.rel.as_os_str().is_empty()).then(|| frame.rel.clone());
                    let shown = frame.path.display().to_string();
                    let message = format!("IO error for operation on {shown}: {}", error.cause);
                    walk.unread(rel, shown, message, error);
                    if let Some(mut done) = frames.pop() {
                        if done.open.is_some() {
                            open -= 1;
                        }
                        done.whole = false;
                        leave(done.left())?;
                    }
                    continue;
                }
            }

            let frame = &frames[at];
            let directory = frame.open.as_ref().expect("held just above");
            let name = listed.name();
            let rel = frame.rel.join(name);
            let path = frame.path.join(name);
            if walk.in_excluded_subtree(&rel) {
                continue;
            }

            // A file, a directory, one the listing does not name — and a
            // link where links are given — is looked at by its name here;
            // what it is now is what the look says.
            let listed_kind = listed.kind();
            let needs_look = match listed_kind {
                None | Some(Kind::File | Kind::Directory) => true,
                // TREE_FIDELITY D2 (slice 5): a link to be given is looked at
                // where it stands, as a file is — what it is now is what the
                // look says.
                Some(Kind::Link) => self.include_symlinks || self.gives_links(),
                Some(_) => false,
            };
            let mut looked = needs_look.then(|| {
                directory
                    .stat(&listed)
                    .map(|found| EntryMetadata::of_stat(&found))
                    .map_err(Unlooked::from)
            });
            // Which directory the look found, for when it is reached again.
            let identity = looked
                .as_ref()
                .and_then(|looked| looked.as_ref().ok())
                .map(|metadata| (metadata.dev(), metadata.ino()));
            let kind = match (&looked, listed_kind) {
                (Some(Ok(metadata)), _) => match metadata.looked_kind() {
                    LookedKind::File => Kind::File,
                    LookedKind::Directory => Kind::Directory,
                    LookedKind::Symlink => Kind::Link,
                    // TREE_FIDELITY D9 (slice 4): what it is, by the look's
                    // own mode — a FIFO the listing could not type is a FIFO.
                    LookedKind::Other => special_kind(metadata.mode()),
                },
                (_, Some(kind)) => kind,
                (Some(Err(_)), None) => {
                    // What the entry is could not be said: as the walk by
                    // path says an entry whose type it could not read.
                    let Some(Err(error)) = looked.take() else {
                        unreachable!("matched just above")
                    };
                    let shown = path.display().to_string();
                    let message = format!("IO error for operation on {shown}: {}", error.cause);
                    walk.unread(Some(rel), shown, message, error);
                    continue;
                }
                (None, None) => unreachable!("an entry of no listed kind is looked at"),
            };
            let opener = EntryOpener::held(directory, &listed);
            let look = || {
                looked.take().unwrap_or_else(|| {
                    directory
                        .stat(&listed)
                        .map(|found| EntryMetadata::of_stat(&found))
                        .map_err(Unlooked::from)
                })
            };
            match kind {
                Kind::Directory => {
                    let enter = walk.directory(rel.clone(), path.clone(), look, &opener)?;
                    if !enter {
                        continue;
                    }
                    make_room(&mut frames, &mut open, at);
                    let directory = frames[at].open.as_ref().expect("held above");
                    match directory.enter_as(&listed, path.clone()) {
                        Ok(entered) => {
                            frames.push(Frame {
                                rel,
                                path,
                                open: Some(entered),
                                reading: true,
                                rest: VecDeque::new(),
                                identity,
                                listed: false,
                                whole: true,
                            });
                            open += 1;
                        }
                        Err(error) => {
                            // TREE_FIDELITY D4: given, and never read.
                            leave(DirectoryLeft {
                                rel: &rel,
                                physically_empty: false,
                                read_whole: false,
                            })?;
                            // TREE_FIDELITY D2: a directory become a link by
                            // the time the walk reaches it is a link — not
                            // entered — and (D9, slice 4) not carried, said
                            // and counted as any link the walk meets.
                            // Anything else is the directory's failure, and
                            // the rest is walked.
                            let a_link = matches!(
                                error.raw_os_error(),
                                Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
                            ) && directory
                                .stat(&listed)
                                .is_ok_and(|found| EntryMetadata::of_stat(&found).is_symlink());
                            if a_link && self.gives_links() {
                                // TREE_FIDELITY D2 (slice 5): and where links
                                // are carried, carried as the link it is.
                                let directory = frames[at].open.as_ref().expect("held above");
                                let parent = frames[at].rel.clone();
                                let shown = path.clone();
                                walk.link(
                                    rel,
                                    path,
                                    || {
                                        directory
                                            .stat(&listed)
                                            .map(|found| EntryMetadata::of_stat(&found))
                                            .map_err(Unlooked::from)
                                    },
                                    || link_target_bytes(directory, &listed, &shown),
                                    |_, target| {
                                        crate::link::points_to_beneath(root_fd, &parent, target)
                                    },
                                    &EntryOpener::held(directory, &listed),
                                )?;
                            } else if a_link {
                                walk.passed_over(
                                    rel,
                                    &path,
                                    crate::not_carried::NotCarriedKind::Link,
                                );
                            } else {
                                let shown = path.display().to_string();
                                let message = format!("IO error for operation on {shown}: {error}");
                                walk.unread(Some(rel), shown, message, error.into());
                            }
                        }
                    }
                }
                Kind::File => walk.file(rel, path, look, &opener)?,
                // TREE_FIDELITY D2 (slice 5): a link, given as the link it is:
                // what it holds read HERE, in the directory the walk holds
                // (`readlinkat`), never through a link on the way to it and
                // never followed; and whether it leads to a directory, only
                // beneath the root the walk holds.
                Kind::Link if self.gives_links() => {
                    let parent = frames[at].rel.clone();
                    let shown = path.clone();
                    walk.link(
                        rel,
                        path,
                        look,
                        || link_target_bytes(directory, &listed, &shown),
                        |_, target| crate::link::points_to_beneath(root_fd, &parent, target),
                        &opener,
                    )?;
                }
                Kind::Link if self.include_symlinks => {
                    walk.symlink(
                        rel,
                        path,
                        look,
                        || directory.link_target(&listed).ok(),
                        &opener,
                    )?;
                }
                // TREE_FIDELITY D9 (slice 4): what is neither file nor
                // directory is not carried — a link, a FIFO, a socket, a
                // device — and is said, by the kind its listing or its look
                // gave: no call is made for it.
                other => {
                    if let Some(kind) = crate::not_carried::NotCarriedKind::of_listed(other) {
                        walk.passed_over(rel, &path, kind);
                    }
                }
            }
        }

        Ok(())
    }

    /// LIST_JOBS "Running": the walk of a list's selection. Its entries ARE
    /// the manifest — nothing else of the source is looked at, and only
    /// listed folders are walked. Each entry is reached beneath the root, a
    /// name at a time from it and never through a link (on Unix by
    /// descriptor, as the walk is), and taken only as what it was when the
    /// list was resolved: a file as a file, a folder — and everything in it,
    /// as it stands now — as a folder, a link as the link. One that is gone,
    /// or is no longer that, or lies inside the destination, is told to
    /// `skipped` and the rest is taken. What is taken passes this walk's
    /// filter as anything any walk gives does (LIST_JOBS rule 2): an
    /// excluded entry, a listed one too, is left out.
    pub(crate) fn walk_selected<F, L>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        selection: Option<(
            &[crate::list_jobs::RunEntry],
            &mut dyn FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
        )>,
        visit: F,
        leave: L,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        match selection {
            None => self.walk_leaving(root, held, visit, leave),
            Some((entries, skipped)) => {
                self.walk_selection(root, held, entries, skipped, visit, leave)
            }
        }
    }

    /// [`Self::walk_selected`] of a selection.
    pub(crate) fn walk_selection<F, L>(
        &self,
        root: &Path,
        held: Option<&SourceRoot>,
        entries: &[crate::list_jobs::RunEntry],
        mut skipped: impl FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
        visit: F,
        mut leave: L,
    ) -> Result<EnumerationOutcome>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        let mut walk = Walk::new(self, root, visit);
        #[cfg(unix)]
        if !self.follow_symlinks && !walked_by_path_in_tests(root) {
            let owned;
            let rooted = match held {
                Some(held) => held,
                None => {
                    owned = SourceRoot::hold(root);
                    &owned
                }
            };
            for entry in entries {
                self.take_held(&mut walk, root, rooted, entry, &mut skipped, &mut leave)?;
            }
            return Ok(walk.outcome);
        }
        for entry in entries {
            self.take_by_path(&mut walk, root, held, entry, &mut skipped, &mut leave)?;
        }
        Ok(walk.outcome)
    }

    /// TREE_FIDELITY D3 (`tf-5e`): the walk of a root that is the operand
    /// itself and no directory ([`crate::rooted::RootLink::Itself`]) — what
    /// stands at its name, looked at in the directory that holds it and never
    /// followed. A file is the root's one entry, read later by its name there
    /// and never through a link; a link, where links are given, is the root's
    /// one entry, carried as the link it is: what it holds read there
    /// (`readlinkat`), what it points to never looked at — so one that leads
    /// out of the tree, or to nothing, is as much a link as any. Nothing there
    /// is a root that does not exist, as of any path; a directory come there
    /// since the root was held is a root that could not be read; anything
    /// else is passed over, as a root of no file always was.
    #[cfg(unix)]
    fn walk_the_operand_itself<F>(
        &self,
        root: &Path,
        rooted: &SourceRoot,
        walk: &mut Walk<'_, F>,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
    {
        let Some(looked) = rooted.look_at_itself() else {
            return Ok(());
        };
        let looked = match looked {
            Ok(found) => found,
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                bail!("enumeration root does not exist: {}", root.display())
            }
            Err(error) => return Err(RootUnread::at(root, error).into()),
        };
        let metadata = EntryMetadata::of_stat(&looked);
        match metadata.looked_kind() {
            LookedKind::File => walk.root_file(root, metadata, &EntryOpener::root(rooted)),
            LookedKind::Symlink if self.gives_links() => {
                match rooted.read_itself_as_a_link() {
                    Some(Ok(target)) => {
                        walk.root_link(root, metadata, target, &EntryOpener::root(rooted))
                    }
                    // What stands there is no link by the time it is read: the
                    // root's own failure, said as any entry's look that failed;
                    // nothing of it is read.
                    Some(Err(error)) => {
                        walk.look_failed(Path::new(""), root, Unlooked::from(error));
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
            LookedKind::Directory => Err(RootUnread::at(
                root,
                io::Error::other(
                    "a directory came to stand at the source's name after it was held",
                ),
            )
            .into()),
            _ => Ok(()),
        }
    }

    /// The source itself as a selection's entry ([`Self::take_held`]), as
    /// the transfer holds it (TREE_FIDELITY D3, `tf-5e`): a folder is walked
    /// beneath its hold; a root that is the operand itself and no folder — a
    /// file, or a link typed with nothing after its name — is looked at in
    /// the directory that holds its name (`fstatat`, `AT_SYMLINK_NOFOLLOW`)
    /// and taken only as what it was: a file read later by its name there, a
    /// link's target read there (`readlinkat`) and nothing it points to
    /// looked at ([`Self::walk_the_operand_itself`] for any walk).
    #[cfg(unix)]
    fn take_the_root_held<F, L>(
        &self,
        walk: &mut Walk<'_, F>,
        root: &Path,
        rooted: &SourceRoot,
        entry: &crate::list_jobs::RunEntry,
        skipped: &mut impl FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
        leave: &mut L,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        use crate::held::Directory;
        use crate::list_jobs::{NowIs, RunSkip, Was};
        use std::collections::VecDeque;

        let now_at_its_name = |rooted: &SourceRoot| match rooted.look_at_itself() {
            Some(Ok(now)) => RunSkip::NowA(now_is(&EntryMetadata::of_stat(&now).looked_kind())),
            Some(Err(error)) => gone_or(&error),
            None => RunSkip::Gone,
        };
        if let Some(looked) = rooted.look_at_itself() {
            let looked = match looked {
                Ok(found) => EntryMetadata::of_stat(&found),
                Err(error) => {
                    skipped(entry, gone_or(&error));
                    return Ok(());
                }
            };
            match (entry.was, looked.looked_kind()) {
                (Was::File, LookedKind::File) => {
                    walk.root_file(root, looked, &EntryOpener::root(rooted))?
                }
                (Was::Link, LookedKind::Symlink) if self.gives_links() => {
                    match rooted.read_itself_as_a_link() {
                        Some(Ok(target)) => {
                            walk.root_link(root, looked, target, &EntryOpener::root(rooted))?
                        }
                        // No link by the time it is read: nothing of it is
                        // read, and what stands there is said.
                        _ => skipped(entry, now_at_its_name(rooted)),
                    }
                }
                (_, now) => skipped(entry, RunSkip::NowA(now_is(&now))),
            }
            return Ok(());
        }
        match (entry.was, rooted.held_directory()) {
            (Was::Folder, Ok(root_fd)) => {
                let listing = Directory::of_held_root(root_fd, root.to_path_buf())
                    .map_err(|error| RootUnread::at(root, error))?;
                self.walk_held_below(
                    walk,
                    root_fd,
                    root_fd,
                    Frame {
                        rel: PathBuf::new(),
                        path: root.to_path_buf(),
                        open: Some(listing),
                        reading: true,
                        rest: VecDeque::new(),
                        identity: None,
                        listed: false,
                        whole: true,
                    },
                    leave,
                )
            }
            (_, Ok(_)) => {
                skipped(entry, RunSkip::NowA(NowIs::Folder));
                Ok(())
            }
            // Typed as a folder (`x/`, `.`) and not held: what its path names
            // now, a link at it followed as the hold follows it — looked at to
            // be said, nothing of it read. A folder that cannot be held is
            // read no more than a walk of it is: the walk's own error.
            (was, Err(not_held)) => {
                match fs::metadata(root) {
                    Ok(found) if was == Was::Folder && found.is_dir() => {
                        return Err(RootUnread::at(root, not_held).into());
                    }
                    Ok(found) => skipped(entry, RunSkip::NowA(now_is(&found.into()))),
                    Err(error) => skipped(entry, gone_or(&error)),
                }
                Ok(())
            }
        }
    }

    /// One entry of a selection, beneath the root `rooted` holds, by
    /// descriptor ([`Self::walk_selection`]).
    #[cfg(unix)]
    fn take_held<F, L>(
        &self,
        walk: &mut Walk<'_, F>,
        root: &Path,
        rooted: &SourceRoot,
        entry: &crate::list_jobs::RunEntry,
        skipped: &mut impl FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
        leave: &mut L,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        use crate::held::Directory;
        use crate::list_jobs::{RunSkip, Was};
        use std::collections::VecDeque;
        use std::os::unix::io::AsRawFd as _;

        let Some((last, way)) = entry.names.split_last() else {
            return self.take_the_root_held(walk, root, rooted, entry, skipped, leave);
        };
        let rel = entry.relative();
        let path = root.join(&rel);
        if walk.in_excluded_subtree(&rel) {
            skipped(entry, RunSkip::InsideTheDestination);
            return Ok(());
        }
        let root_fd = match rooted.held_directory() {
            Ok(fd) => fd,
            Err(error) => {
                // The source, held as typed (`tf-5e`), is no folder now: a
                // link standing at its name is on the entry's way.
                let through = matches!(
                    rooted.look_at_itself(),
                    Some(Ok(found))
                        if matches!(EntryMetadata::of_stat(&found).looked_kind(), LookedKind::Symlink)
                );
                skipped(
                    entry,
                    if through {
                        RunSkip::ThroughALink
                    } else {
                        gone_or(&error)
                    },
                );
                return Ok(());
            }
        };
        // Each name on the way: a directory, entered in the one before,
        // never through a link.
        let mut here: Option<std::os::unix::io::OwnedFd> = None;
        for name in way {
            let at = here.as_ref().map_or(root_fd, |fd| fd.as_raw_fd());
            let name = name.to_path().into_os_string();
            match crate::held::search_in(at, &name) {
                Ok(next) => here = Some(next),
                Err(error) => {
                    skipped(entry, on_the_way(at, &name, &error));
                    return Ok(());
                }
            }
        }
        let parent = here.as_ref().map_or(root_fd, |fd| fd.as_raw_fd());
        let last = last.to_path().into_os_string();
        let found = match crate::held::stat_in(parent, &last) {
            Ok(found) => EntryMetadata::of_stat(&found),
            Err(error) => {
                skipped(entry, gone_or(&error));
                return Ok(());
            }
        };
        let c_last = std::ffi::CString::new(last.as_encoded_bytes())
            .map_err(|_| eyre::eyre!("a listed name holds a NUL"))?;
        let opener = EntryOpener::named(parent, &c_last);
        match (entry.was, found.looked_kind()) {
            (Was::File, LookedKind::File) => walk.file(rel, path, || Ok(found), &opener)?,
            (Was::Link, LookedKind::Symlink) if self.gives_links() => {
                let target = read_link_named(parent, &c_last);
                walk.link(
                    rel,
                    path,
                    || Ok(found),
                    || target,
                    |below, target| crate::link::points_to_beneath(root_fd, below, target),
                    &opener,
                )?;
            }
            (Was::Folder, LookedKind::Directory) => {
                if !walk.directory(rel.clone(), path.clone(), || Ok(found), &opener)? {
                    return Ok(());
                }
                // Held as the very directory the look found: entered once,
                // never through a link, and compared.
                let looked = (found.dev(), found.ino());
                crate::held::before_holding(&path);
                let listing = crate::held::search_in(parent, &last).and_then(|base| {
                    let listing = Directory::of_held_root(base.as_raw_fd(), path.clone())?;
                    Ok((base, listing))
                });
                match listing {
                    Ok((base, listing))
                        if listing
                            .itself()
                            .is_ok_and(|now| now.identity == Some(looked)) =>
                    {
                        self.walk_held_below(
                            walk,
                            root_fd,
                            base.as_raw_fd(),
                            Frame {
                                rel,
                                path,
                                open: Some(listing),
                                reading: true,
                                rest: VecDeque::new(),
                                identity: Some(looked),
                                listed: false,
                                whole: true,
                            },
                            leave,
                        )?;
                    }
                    failed => {
                        // Given, and not read: not carried.
                        leave(DirectoryLeft {
                            rel: &rel,
                            physically_empty: false,
                            read_whole: false,
                        })?;
                        skipped(
                            entry,
                            match failed {
                                Err(error) => on_the_way(parent, &last, &error),
                                Ok(_) => RunSkip::Gone,
                            },
                        );
                    }
                }
            }
            (_, now) => skipped(entry, RunSkip::NowA(now_is(&now))),
        }
        Ok(())
    }

    /// One entry of a selection by its path — off Unix, where nothing is
    /// held, and where a guard asks for it ([`Self::walk_selection`]): each
    /// name on the way looked at itself and never followed, the entry
    /// itself looked at and taken only as what it was.
    fn take_by_path<F, L>(
        &self,
        walk: &mut Walk<'_, F>,
        root: &Path,
        held: Option<&SourceRoot>,
        entry: &crate::list_jobs::RunEntry,
        skipped: &mut impl FnMut(&crate::list_jobs::RunEntry, crate::list_jobs::RunSkip),
        leave: &mut L,
    ) -> Result<()>
    where
        F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
        L: FnMut(DirectoryLeft<'_>) -> Result<()>,
    {
        use crate::list_jobs::{RunSkip, Was};
        let rel = entry.relative();
        let path = root.join(&rel);
        if !entry.names.is_empty() && walk.in_excluded_subtree(&rel) {
            skipped(entry, RunSkip::InsideTheDestination);
            return Ok(());
        }
        let mut way = root.to_path_buf();
        for name in entry.names.iter().rev().skip(1).rev() {
            way.push(name.to_path());
            match fs::symlink_metadata(&way) {
                Ok(found) if found.is_dir() => {}
                Ok(found) if found.file_type().is_symlink() => {
                    skipped(entry, RunSkip::ThroughALink);
                    return Ok(());
                }
                Ok(_) => {
                    skipped(entry, RunSkip::Gone);
                    return Ok(());
                }
                Err(error) => {
                    skipped(entry, gone_or(&error));
                    return Ok(());
                }
            }
        }
        // The source itself is the operand as typed: a link at it followed.
        let found = if entry.names.is_empty() {
            fs::metadata(&path)
        } else {
            fs::symlink_metadata(&path)
        };
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                skipped(entry, gone_or(&error));
                return Ok(());
            }
        };
        let metadata = EntryMetadata::from(&found);
        let opener = EntryOpener::by_path();
        match (entry.was, metadata.kind) {
            (Was::File, LookedKind::File) if entry.names.is_empty() => {
                self.walk_by_path_below(walk, root, held, Path::new(""), leave)?;
            }
            (Was::File, LookedKind::File) => walk.file(rel, path, || Ok(metadata), &opener)?,
            (Was::Folder, LookedKind::Directory) if entry.names.is_empty() => {
                self.walk_by_path_below(walk, root, held, Path::new(""), leave)?;
            }
            (Was::Folder, LookedKind::Directory) => {
                if walk.directory(rel.clone(), path.clone(), || Ok(metadata), &opener)? {
                    self.walk_by_path_below(walk, root, held, &rel, leave)?;
                }
            }
            #[cfg(unix)]
            (Was::Link, LookedKind::Symlink) if self.gives_links() => {
                use std::os::unix::ffi::OsStringExt as _;
                let root_held = fs::File::open(root).ok();
                walk.link(
                    rel,
                    path.clone(),
                    || Ok(metadata),
                    || fs::read_link(&path).map(|target| target.into_os_string().into_vec()),
                    |below, target| match &root_held {
                        Some(held) => crate::link::points_to_beneath(
                            std::os::unix::io::AsRawFd::as_raw_fd(held),
                            below,
                            target,
                        ),
                        None => crate::generated::LinkPointsTo::NotKnown,
                    },
                    &opener,
                )?;
            }
            (_, now) => skipped(entry, RunSkip::NowA(now_is(&now))),
        }
        Ok(())
    }
}

/// LIST_JOBS "Running": what stands where an entry was, as said.
fn now_is(kind: &LookedKind) -> crate::list_jobs::NowIs {
    use crate::list_jobs::NowIs;
    match kind {
        LookedKind::File => NowIs::File,
        LookedKind::Directory => NowIs::Folder,
        LookedKind::Symlink => NowIs::Link,
        LookedKind::Other => NowIs::Other,
    }
}

impl From<fs::Metadata> for LookedKind {
    fn from(found: fs::Metadata) -> Self {
        EntryMetadata::from(&found).kind
    }
}

/// LIST_JOBS "Running": an entry that could not be looked at — gone, where
/// nothing stands there (or a file stands where the path goes on).
fn gone_or(error: &io::Error) -> crate::list_jobs::RunSkip {
    use crate::list_jobs::RunSkip;
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
        return RunSkip::Gone;
    }
    if error.kind() == io::ErrorKind::NotFound {
        return RunSkip::Gone;
    }
    RunSkip::NotLookedAt(error.kind())
}

/// LIST_JOBS "Running": a directory on an entry's way, `name` in `at`, could
/// not be entered — a link stands there (the open refuses to follow it), or
/// nothing.
#[cfg(unix)]
fn on_the_way(
    at: std::os::unix::io::RawFd,
    name: &std::ffi::OsStr,
    error: &io::Error,
) -> crate::list_jobs::RunSkip {
    let a_link = matches!(
        error.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
    ) && crate::held::stat_in(at, name)
        .is_ok_and(|found| EntryMetadata::of_stat(&found).is_symlink());
    if a_link {
        crate::list_jobs::RunSkip::ThroughALink
    } else {
        gone_or(error)
    }
}

/// What the link `name` in the directory `at` holds, as bytes — read there
/// (`readlinkat`), never through a link on the way.
#[cfg(unix)]
fn read_link_named(at: std::os::unix::io::RawFd, name: &std::ffi::CStr) -> io::Result<Vec<u8>> {
    let mut held = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: `at` is open for the call, `name` is NUL-terminated and `held`
    // a buffer of the length given, each outliving it.
    let read = unsafe { libc::readlinkat(at, name.as_ptr(), held.as_mut_ptr().cast(), held.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    held.truncate(read as usize);
    Ok(held)
}

/// The entry `name` in the directory `at`, opened there with `flags`, never
/// through a link standing at its name (`O_NOFOLLOW`).
#[cfg(unix)]
fn open_named(
    at: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> io::Result<fs::File> {
    use std::os::unix::io::FromRawFd as _;
    // SAFETY: `at` is open for the call and `name` NUL-terminated, both
    // outliving it.
    let fd = unsafe {
        libc::openat(
            at,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is an open descriptor nothing else owns.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

/// TREE_FIDELITY D2 (slice 5): what the link `listed` holds, read in the
/// directory the walk holds (`readlinkat`) — its bytes, as the system gave
/// them — never by a path looked up again.
#[cfg(unix)]
fn link_target_bytes(
    directory: &crate::held::Directory,
    listed: &crate::held::Listed,
    shown: &Path,
) -> io::Result<Vec<u8>> {
    use std::os::unix::ffi::OsStringExt as _;
    before_a_link_is_read(shown);
    directory
        .link_target(listed)
        .map(|target| target.into_os_string().into_vec())
}

/// Test seam (TREE_FIDELITY slice 5): hooks run after a walk has looked at a
/// link and before it reads what the link holds, keyed by a path the link's
/// starts with — for a guard to exchange the directory it is in. Production
/// never sets it.
#[cfg(all(test, unix))]
pub(crate) static BEFORE_A_LINK_IS_READ: std::sync::Mutex<
    Vec<(PathBuf, std::sync::Arc<dyn Fn(&Path) + Send + Sync>)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn before_a_link_is_read(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<std::sync::Arc<dyn Fn(&Path) + Send + Sync>> = BEFORE_A_LINK_IS_READ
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

/// TREE_FIDELITY D9 (slice 4): what an entry that is no file, no directory
/// and no link is, by its whole `mode` — what a look found where its
/// listing gave no type.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn special_kind(mode: u32) -> crate::listing::Kind {
    use crate::listing::Kind;
    match mode & (libc::S_IFMT as u32) {
        kind if kind == libc::S_IFIFO as u32 => Kind::Fifo,
        kind if kind == libc::S_IFSOCK as u32 => Kind::Socket,
        kind if kind == libc::S_IFCHR as u32 => Kind::CharDevice,
        kind if kind == libc::S_IFBLK as u32 => Kind::BlockDevice,
        _ => Kind::Other,
    }
}

/// One directory the walk by descriptor is in.
#[cfg(unix)]
struct Frame {
    rel: PathBuf,
    path: PathBuf,
    /// Held — or let go, at the bound, its listing read to its end
    /// into `rest`.
    open: Option<crate::held::Directory>,
    /// Its entries come from `open`'s listing, not from `rest`.
    reading: bool,
    rest: std::collections::VecDeque<io::Result<crate::held::Listed>>,
    /// Which directory the walk's look found it to be, for when it
    /// is reached again; none for the root, which is held.
    identity: Option<(u64, u64)>,
    /// TREE_FIDELITY D4 (slice 3): its listing named an entry.
    listed: bool,
    /// And nothing of it failed.
    whole: bool,
}

/// TREE_FIDELITY D4 (slice 3): one directory the walk by path is in.
struct PathOpen {
    depth: usize,
    rel: PathBuf,
    path: PathBuf,
    listed: bool,
    whole: bool,
}

impl PathOpen {
    fn of(depth: usize, rel: PathBuf, path: PathBuf) -> Self {
        Self {
            depth,
            rel,
            path,
            listed: false,
            whole: true,
        }
    }
}

#[cfg(unix)]
impl Frame {
    /// TREE_FIDELITY D4 (slice 3): what the walk knows of it as it is done
    /// with it.
    fn left(&self) -> DirectoryLeft<'_> {
        DirectoryLeft {
            rel: &self.rel,
            physically_empty: !self.listed && self.whole,
            read_whole: self.whole,
        }
    }

    /// Let go of its descriptor, keeping what is left of its
    /// listing.
    fn let_go(&mut self) {
        if let Some(mut open) = self.open.take() {
            if self.reading {
                while let Some(entry) = open.next_entry() {
                    self.rest.push_back(entry);
                }
                self.reading = false;
            }
        }
    }
}

/// Test seam: the roots a walk goes BY PATH beneath, though it would go by
/// descriptor — for a guard to compare what a whole scan carries walked each
/// way. Production never sets it.
#[cfg(all(test, unix))]
static WALKED_BY_PATH_BENEATH: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(all(unix, not(test)))]
fn walked_by_path_in_tests(_root: &Path) -> bool {
    false
}

#[cfg(all(unix, test))]
fn walked_by_path_in_tests(root: &Path) -> bool {
    WALKED_BY_PATH_BENEATH
        .lock()
        .is_ok_and(|roots| roots.iter().any(|under| root.starts_with(under)))
}

/// Walk every root beneath `under` by path while the guard lives.
#[cfg(all(test, unix))]
pub(crate) fn walk_by_path_beneath(under: &Path) -> impl Drop {
    struct Cleared(PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut roots) = WALKED_BY_PATH_BENEATH.lock() {
                roots.retain(|under| under != &self.0);
            }
        }
    }
    WALKED_BY_PATH_BENEATH
        .lock()
        .expect("walk seams")
        .push(under.to_path_buf());
    Cleared(under.to_path_buf())
}

/// TREE_FIDELITY D2 (slice 2): the walk come back to `frames[at]`, let go
/// at the bound with entries of it still to be walked — and so every frame
/// with it, the highest being let go first — reaches it again: a name at a
/// time down from the root `root` holds, none of them followed. The last
/// `holds` directories on that way (`at` among them) are held again, for
/// the walk goes back up through them next; each only while it is the
/// directory the walk read there. An error where `at` cannot be reached so,
/// or is no longer the directory the walk was reading.
#[cfg(unix)]
fn reach_again(
    root: std::os::unix::io::RawFd,
    frames: &mut [Frame],
    at: usize,
    holds: usize,
) -> std::result::Result<(), Unlooked> {
    use std::os::unix::io::{AsRawFd as _, OwnedFd};
    /// Where the way down stands: the root, a passage on the way to the
    /// directories held, or one of them.
    enum Step {
        Root,
        Passage(OwnedFd),
        Held(usize),
    }
    let no_longer = || Unlooked {
        kind: None,
        cause: "it is no longer the directory the walk was reading".to_string(),
    };
    let first_held = (at + 1).saturating_sub(holds);
    let mut step = Step::Root;
    for index in 0..=at {
        if index == 0 {
            if first_held == 0 {
                frames[0].open = Some(crate::held::Directory::of_held_root(
                    root,
                    frames[0].path.clone(),
                )?);
            }
            continue;
        }
        let from = match &step {
            Step::Root => root,
            Step::Passage(fd) => fd.as_raw_fd(),
            Step::Held(held) => frames[*held]
                .open
                .as_ref()
                .expect("held on the way down")
                .raw_fd(),
        };
        let name = frames[index]
            .rel
            .file_name()
            .expect("a directory below the root has a name")
            .to_os_string();
        if index < first_held {
            step = Step::Passage(crate::held::search_in(from, &name)?);
            continue;
        }
        let reached = crate::held::Directory::named_in(from, &name, frames[index].path.clone())?;
        if let Some(identity) = frames[index].identity {
            if reached.itself()?.identity != Some(identity) {
                return Err(no_longer());
            }
        }
        frames[index].open = Some(reached);
        step = Step::Held(index);
    }
    Ok(())
}

/// The root of a walk could not be read: the walk ends, as it always has,
/// with the system's error beneath it, of its own kind.
#[cfg(unix)]
#[derive(Debug)]
struct RootUnread {
    path: PathBuf,
    error: io::Error,
}

#[cfg(unix)]
impl RootUnread {
    fn at(path: &Path, error: io::Error) -> Self {
        Self {
            path: path.to_path_buf(),
            error,
        }
    }
}

#[cfg(unix)]
impl std::fmt::Display for RootUnread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "IO error for operation on {}: {}",
            self.path.display(),
            self.error
        )
    }
}

#[cfg(unix)]
impl std::error::Error for RootUnread {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// A look that failed, as a walk records it: the system's kind, where the
/// error is the system's, and its words.
#[derive(Debug)]
struct Unlooked {
    kind: Option<io::ErrorKind>,
    cause: String,
}

impl From<io::Error> for Unlooked {
    fn from(error: io::Error) -> Self {
        Self {
            kind: Some(error.kind()),
            cause: error.to_string(),
        }
    }
}

impl Unlooked {
    fn of_walk(error: walkdir::Error) -> Self {
        Self {
            kind: error.io_error().map(io::Error::kind),
            cause: error
                .io_error()
                .map_or_else(|| error.to_string(), ToString::to_string),
        }
    }
}

/// How a walk opens an entry it gave, to read it — where the walk found
/// it: on Unix by its name in the directory the walk holds, never through
/// a link at that name; where the walk goes by path, by its path, as it
/// was always opened. Each way is asked with the entry's path
/// (`EnumeratedEntry::absolute_path`), for what it says and for the walk by
/// path to open.
pub(crate) struct EntryOpener<'a> {
    at: OpenAt<'a>,
}

enum OpenAt<'a> {
    #[cfg(unix)]
    Held(&'a crate::held::Directory, &'a crate::held::Listed),
    /// LIST_JOBS "Running": by its name in the directory a selection's walk
    /// reached it in, held.
    #[cfg(unix)]
    Named(std::os::unix::io::RawFd, &'a std::ffi::CStr),
    /// The root, which is one file: as the source holds it.
    Root(&'a SourceRoot),
    Path,
}

impl<'a> EntryOpener<'a> {
    #[cfg(unix)]
    fn held(directory: &'a crate::held::Directory, listed: &'a crate::held::Listed) -> Self {
        Self {
            at: OpenAt::Held(directory, listed),
        }
    }

    fn root(root: &'a SourceRoot) -> Self {
        Self {
            at: OpenAt::Root(root),
        }
    }

    #[cfg(unix)]
    fn named(directory: std::os::unix::io::RawFd, name: &'a std::ffi::CStr) -> Self {
        Self {
            at: OpenAt::Named(directory, name),
        }
    }

    /// The entry at a path, opened by it.
    pub(crate) fn by_path() -> Self {
        Self { at: OpenAt::Path }
    }

    /// The entry at `path` opened to be read without waiting, kept only if
    /// what was opened is a regular file ([`crate::copy::open_regular`]'s
    /// rule).
    pub(crate) fn open_regular(&self, path: &Path) -> io::Result<fs::File> {
        match self.at {
            #[cfg(unix)]
            OpenAt::Held(directory, listed) => {
                let file = fs::File::from(
                    directory.open_entry(listed, libc::O_RDONLY | libc::O_NONBLOCK)?,
                );
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other(format!(
                        "{} is not a regular file",
                        path.display()
                    )));
                }
                Ok(file)
            }
            #[cfg(unix)]
            OpenAt::Named(directory, name) => {
                let file = open_named(directory, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other(format!(
                        "{} is not a regular file",
                        path.display()
                    )));
                }
                Ok(file)
            }
            OpenAt::Root(root) => root.open_regular(Path::new("")),
            OpenAt::Path => crate::copy::open_regular(path),
        }
    }

    /// The entry at `path` itself opened to be read, without waiting and
    /// never through a link at its name, whatever it is.
    #[cfg(unix)]
    pub(crate) fn open_unfollowed(&self, path: &Path) -> io::Result<fs::File> {
        match self.at {
            OpenAt::Held(directory, listed) => Ok(fs::File::from(
                directory.open_entry(listed, libc::O_RDONLY | libc::O_NONBLOCK)?,
            )),
            OpenAt::Named(directory, name) => {
                open_named(directory, name, libc::O_RDONLY | libc::O_NONBLOCK)
            }
            OpenAt::Root(_) | OpenAt::Path => {
                use std::os::unix::fs::OpenOptionsExt as _;
                fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(path)
            }
        }
    }
}

/// One walk's decisions, shared by the walk by path and the walk by
/// descriptor: which entries are given, which pruned, which failed and how.
struct Walk<'w, F> {
    enumerator: &'w FileEnumerator,
    filter: FileFilter,
    root: &'w Path,
    outcome: EnumerationOutcome,
    visit: F,
}

impl<'w, F> Walk<'w, F>
where
    F: FnMut(EnumeratedEntry, &EntryOpener<'_>) -> Result<()>,
{
    fn new(enumerator: &'w FileEnumerator, root: &'w Path, visit: F) -> Self {
        Self {
            enumerator,
            filter: enumerator.filter.clone_without_cache(),
            root,
            outcome: EnumerationOutcome::default(),
            visit,
        }
    }

    /// A directory below the root that could not be read — or, with no
    /// `rel`, a listing that failed partway, said without the directory it
    /// was reading. unselected-vanished-blocks: a directory the run selects
    /// nothing at or below is no failure of it, read or not.
    fn unread(&mut self, rel: Option<PathBuf>, shown: String, message: String, error: Unlooked) {
        if let Some(below) = &rel {
            if !self.filter.selects_below(below) {
                self.filter.note_pruned(below);
                return;
            }
        }
        self.outcome.suppressed_errors.push(SuppressedScanError {
            path: shown,
            kind: error.kind,
            message,
            relative_path: rel,
            cause: error.cause,
            of_entry: false,
        });
    }

    /// Whether `rel` lies in the subtree the walk leaves out (a
    /// destination nested in its source).
    fn in_excluded_subtree(&self, rel: &Path) -> bool {
        self.enumerator
            .excluded_subtree
            .as_deref()
            .is_some_and(|excluded| rel_starts_with_excluded(rel, excluded))
    }

    /// cr-r49-4: an entry the list reads again, come to — said by the walk,
    /// whatever it holds or the rules then make of it.
    fn rereads(&self, rel: &Path) -> bool {
        self.filter.rereads() && self.filter.files_from_unread.contains(rel)
    }

    /// The root, which is one file, looked at as `metadata`.
    fn root_file(
        &mut self,
        path: &Path,
        metadata: EntryMetadata,
        opener: &EntryOpener<'_>,
    ) -> Result<()> {
        let size = metadata.len();
        let mtime = metadata.modified().ok();
        let rel = PathBuf::new();
        // cr-ecm9-3: filtered under the file's OWN NAME, as a
        // transfer of the same source filters it
        // (`filter_manifest`). Asked about the empty path, a
        // `--files-from` list never held it and a rule that
        // names it never matched: `check` compared nothing —
        // or everything — where `copy` did the opposite. The
        // empty relative path is still what is emitted.
        //
        // cr-ecm10-4: or under the name it is told to answer
        // to — a destination file compared with a source file
        // of another name is the same one entry.
        // By that name for a list AND for a pattern, which
        // reads an entry's name off the path it is given.
        let renamed = self
            .enumerator
            .root_file_name
            .as_deref()
            .map(|name| path.with_file_name(name));
        let asked = renamed.as_deref().unwrap_or(path);
        let named = asked.file_name().map(Path::new).unwrap_or(&rel);
        // cr-ecm11-1: or because a retry's list holds the
        // source itself — which only a root that IS a file
        // answers to, here and nowhere below.
        if self
            .filter
            .allows_root_file(Some(named), asked, size, mtime)
        {
            (self.visit)(
                EnumeratedEntry {
                    absolute_path: path.to_path_buf(),
                    // Empty relative path so src_root.join(rel) === src_root
                    // and dest_root.join(rel) === dest_root.
                    relative_path: PathBuf::new(),
                    metadata,
                    kind: EntryKind::File { size },
                },
                opener,
            )?;
        }
        Ok(())
    }

    /// TREE_FIDELITY D3 (`tf-5e`): the root, which is one link — the operand
    /// itself — looked at as `metadata` and holding `target`: given as the
    /// link it is, under the empty name as a root file is, taken or left by
    /// its own name (or the name it answers to) as a root file is, by no size
    /// or age. What it points to is not known, and not asked: nothing lies
    /// beneath a link.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn root_link(
        &mut self,
        path: &Path,
        metadata: EntryMetadata,
        target: Vec<u8>,
        opener: &EntryOpener<'_>,
    ) -> Result<()> {
        let rel = PathBuf::new();
        let renamed = self
            .enumerator
            .root_file_name
            .as_deref()
            .map(|name| path.with_file_name(name));
        let asked = renamed.as_deref().unwrap_or(path);
        let named = asked.file_name().map(Path::new).unwrap_or(&rel);
        if self.filter.allows_root_link(Some(named), asked) {
            (self.visit)(
                EnumeratedEntry {
                    absolute_path: path.to_path_buf(),
                    relative_path: PathBuf::new(),
                    metadata,
                    kind: EntryKind::Link {
                        target,
                        points_to: crate::generated::LinkPointsTo::NotKnown,
                    },
                },
                opener,
            )?;
        }
        Ok(())
    }

    /// A directory below the root: given, or pruned, or failed — and
    /// whether the walk is to enter it.
    fn directory(
        &mut self,
        rel: PathBuf,
        path: PathBuf,
        look: impl FnOnce() -> std::result::Result<EntryMetadata, Unlooked>,
        opener: &EntryOpener<'_>,
    ) -> Result<bool> {
        if self.rereads(&rel) {
            self.outcome.reread_seen.push(rel.clone());
        }
        // audit-19: a pruned directory is skipped before it is read, so
        // nothing beneath it is ever opened.
        if !self.filter.allows_dir(&rel, &path) {
            self.filter.note_pruned(&rel);
            return Ok(false);
        }

        // scan-entry-look-ends-run: a directory the walk listed and
        // could not look at is that directory's failure — nothing
        // below it is read — and the walk goes on. It ended the
        // whole scan, and the run with it.
        let metadata = match look() {
            Ok(metadata) => metadata,
            Err(error) => {
                // unselected-vanished-blocks: when the run selects
                // something at or below it.
                if self.filter.selects_below(&rel) {
                    self.outcome
                        .suppressed_errors
                        .push(SuppressedScanError::look_failed(
                            &rel,
                            &path,
                            error.kind,
                            error.cause,
                        ));
                } else {
                    self.filter.note_pruned(&rel);
                }
                return Ok(false);
            }
        };

        (self.visit)(
            EnumeratedEntry {
                absolute_path: path,
                relative_path: rel,
                metadata,
                kind: EntryKind::Directory,
            },
            opener,
        )?;
        Ok(true)
    }

    /// A regular file below the root.
    fn file(
        &mut self,
        rel: PathBuf,
        path: PathBuf,
        look: impl FnOnce() -> std::result::Result<EntryMetadata, Unlooked>,
        opener: &EntryOpener<'_>,
    ) -> Result<()> {
        // scan-entry-look-ends-run: a file the walk listed and could
        // not look at is that file's failure, when the rules that
        // read a name take it (its size and time are not known); the
        // walk goes on. It ended the whole scan. unselected-vanished-
        // blocks: the run's rules, not the walk's excludes alone.
        let metadata = match look() {
            Ok(metadata) => metadata,
            Err(error) => {
                self.look_failed(&rel, &path, error);
                return Ok(());
            }
        };
        if self.rereads(&rel) {
            self.outcome.reread_seen.push(rel.clone());
        }
        let size = metadata.len();
        let mtime = metadata.modified().ok();

        if !self.filter.allows_entry(Some(&rel), &path, size, mtime) {
            self.filter.note_pruned(&rel);
            return Ok(());
        }

        (self.visit)(
            EnumeratedEntry {
                absolute_path: path,
                relative_path: rel,
                metadata,
                kind: EntryKind::File { size },
            },
            opener,
        )
    }

    /// A link below the root, where links are given — never followed.
    fn symlink(
        &mut self,
        rel: PathBuf,
        path: PathBuf,
        look: impl FnOnce() -> std::result::Result<EntryMetadata, Unlooked>,
        target: impl FnOnce() -> Option<PathBuf>,
        opener: &EntryOpener<'_>,
    ) -> Result<()> {
        // scan-entry-look-ends-run: as a file's.
        let metadata = match look() {
            Ok(metadata) => metadata,
            Err(error) => {
                self.look_failed(&rel, &path, error);
                return Ok(());
            }
        };
        let mtime = metadata.modified().ok();

        if !self.filter.allows_entry(Some(&rel), &path, 0, mtime) {
            self.filter.note_pruned(&rel);
            return Ok(());
        }

        (self.visit)(
            EnumeratedEntry {
                absolute_path: path,
                relative_path: rel,
                metadata,
                kind: EntryKind::Symlink { target: target() },
            },
            opener,
        )
    }

    /// TREE_FIDELITY D2 (slice 5): a link below the root, where the walk
    /// gives links as links — taken or left by its name as a file is (D4:
    /// sizes and ages take none), looked at where it stands (`look`, never
    /// followed), and what it holds read where it stands (`target`). A link
    /// whose look or read fails — one that is no link by the time it is
    /// read among them — is that entry's failure, where the run selects it;
    /// never the file it points to. `points_to` is asked of the directory it
    /// is in below the root, and of what it holds.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(unix), allow(dead_code))]
    fn link(
        &mut self,
        rel: PathBuf,
        path: PathBuf,
        look: impl FnOnce() -> std::result::Result<EntryMetadata, Unlooked>,
        target: impl FnOnce() -> io::Result<Vec<u8>>,
        points_to: impl FnOnce(&Path, &[u8]) -> crate::generated::LinkPointsTo,
        opener: &EntryOpener<'_>,
    ) -> Result<()> {
        if !(self.filter.allows_name(&rel, &path)
            && self.filter.selects_file(&rel, self.root, None, None))
        {
            self.filter.note_pruned(&rel);
            return Ok(());
        }
        let metadata = match look() {
            Ok(metadata) => metadata,
            Err(error) => {
                self.look_failed(&rel, &path, error);
                return Ok(());
            }
        };
        let target = match target() {
            Ok(target) => target,
            Err(error) => {
                self.look_failed(&rel, &path, Unlooked::from(error));
                return Ok(());
            }
        };
        let parent = rel.parent().unwrap_or(Path::new("")).to_path_buf();
        let points_to = points_to(&parent, &target);
        (self.visit)(
            EnumeratedEntry {
                absolute_path: path,
                relative_path: rel,
                metadata,
                kind: EntryKind::Link { target, points_to },
            },
            opener,
        )
    }

    /// TREE_FIDELITY D9 (slice 4): an entry below the root the walk does not
    /// carry, of `kind` — recorded where the walk records such entries and
    /// the run selects it by its name (D4: as a file's name is read; sizes
    /// and ages take none of them); else left out, as an excluded file is.
    fn passed_over(&mut self, rel: PathBuf, path: &Path, kind: crate::not_carried::NotCarriedKind) {
        let Some(record) = self.enumerator.passed_over.as_deref() else {
            return;
        };
        if self.filter.allows_name(&rel, path)
            && self.filter.selects_file(&rel, self.root, None, None)
        {
            record.not_carried(&rel, kind);
        } else {
            self.filter.note_pruned(&rel);
        }
    }

    /// A file's or a link's own look failed: its failure where the rules
    /// that read a name take it, else left out.
    fn look_failed(&mut self, rel: &Path, path: &Path, error: Unlooked) {
        if self.filter.allows_name(rel, path)
            && self.filter.selects_file(rel, self.root, None, None)
        {
            self.outcome
                .suppressed_errors
                .push(SuppressedScanError::look_failed(
                    rel,
                    path,
                    error.kind,
                    error.cause,
                ));
        } else {
            self.filter.note_pruned(rel);
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn rel_starts_with_excluded(rel: &Path, excluded: &Path) -> bool {
    let mut rel_comps = rel.components();
    for ex_comp in excluded.components() {
        let Some(r_comp) = rel_comps.next() else {
            return false;
        };
        if r_comp != ex_comp
            && r_comp.as_os_str().to_string_lossy().to_lowercase()
                != ex_comp.as_os_str().to_string_lossy().to_lowercase()
        {
            return false;
        }
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn rel_starts_with_excluded(rel: &Path, excluded: &Path) -> bool {
    rel.starts_with(excluded)
}

fn relative_path(root: &Path, path: &Path) -> PathBuf {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("."),
        Ok(rel) => rel.to_path_buf(),
        Err(_) => PathBuf::from(path),
    }
}

impl EnumeratedEntry {
    pub fn into_file_entry(self) -> Option<FileEntry> {
        match self.kind {
            EntryKind::File { size } => Some(FileEntry {
                path: self.absolute_path,
                size,
                is_directory: false,
            }),
            EntryKind::Directory => Some(FileEntry {
                path: self.absolute_path,
                size: 0,
                is_directory: true,
            }),
            EntryKind::Symlink { .. } | EntryKind::Link { .. } => None,
        }
    }
}

#[cfg(test)]
impl FileEnumerator {
    pub fn enumerate_local_with_symlinks(&self, root: &Path) -> Result<Vec<EnumeratedEntry>> {
        self.clone().include_symlinks(true).enumerate_local(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// scan-entry-look-ends-run: an entry the walk lists and cannot look at
    /// — every one in a directory that can be read and not entered — is a
    /// suppressed error of that entry's own, said to be so, and the walk
    /// goes on; one whose name the rules leave out is no error. One such
    /// look ended the whole walk with an error.
    #[cfg(unix)]
    #[test]
    fn an_entry_that_cannot_be_looked_at_is_its_own_error_and_the_walk_goes_on() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("half/sub")).unwrap();
        std::fs::write(root.join("half/f"), b"f").unwrap();
        std::fs::write(root.join("half/x.log"), b"x").unwrap();
        std::fs::write(root.join("top"), b"t").unwrap();
        let half = root.join("half");
        std::fs::set_permissions(&half, std::fs::Permissions::from_mode(0o644)).unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = Restore(half.clone());
        if std::fs::symlink_metadata(half.join("f")).is_ok() {
            eprintln!("skipping: running privileged, a look below mode 644 is not refused");
            return;
        }
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["*.log".into()];
        let (entries, outcome) = FileEnumerator::new(filter)
            .enumerate_local_capturing(root)
            .expect("the walk goes on");
        let seen: Vec<PathBuf> = entries.into_iter().map(|e| e.relative_path).collect();
        assert!(seen.contains(&PathBuf::from("top")), "{seen:?}");
        let mut failed: Vec<(PathBuf, bool)> = outcome
            .suppressed_errors
            .iter()
            .map(|error| (error.relative_path.clone().expect("named"), error.of_entry))
            .collect();
        failed.sort();
        assert_eq!(
            failed,
            [
                (PathBuf::from("half/f"), true),
                (PathBuf::from("half/sub"), true)
            ]
        );
    }

    #[test]
    fn enumerate_file_root_emits_file() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("solo.txt");
        std::fs::write(&file, b"hello").unwrap();

        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(&file).unwrap();

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(matches!(entry.kind, EntryKind::File { size: 5 }));
        assert_eq!(entry.absolute_path, file);
        // Empty relative path so downstream join(src_root, rel) == src_root.
        assert_eq!(entry.relative_path, PathBuf::new());
    }

    #[test]
    fn enumerate_empty_dir_root_emits_nothing() {
        let tmp = tempdir().unwrap();
        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();
        assert!(entries.is_empty(), "empty dir should yield no entries");
    }

    #[test]
    fn enumerate_dir_root_does_not_emit_self() {
        // Pre-existing behavior: the directory root itself is never emitted;
        // only its contents are. Regression guard for the depth-0 skip.
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(tmp.path().join("b.txt"), b"b").unwrap();

        let enumerator = FileEnumerator::new(FileFilter::default());
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();

        // Two files, no Directory entry for the root itself.
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|e| matches!(e.kind, EntryKind::File { .. })));
    }

    #[test]
    fn enumerate_file_root_respects_filter() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("blocked.log");
        std::fs::write(&file, b"data").unwrap();

        let mut filter = FileFilter::default();
        filter.exclude_files.push("*.log".to_string());
        let enumerator = FileEnumerator::new(filter);
        let entries = enumerator.enumerate_local(&file).unwrap();

        assert!(
            entries.is_empty(),
            "excluded file at root should be skipped"
        );
    }

    #[test]
    fn excluded_subtree_prunes_directory_without_recording_in_pruned_paths() {
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("keep.txt"), b"keep").unwrap();
        std::fs::write(tmp.path().join("ignored.log"), b"log").unwrap();
        let backup_sub = tmp.path().join("backup").join("sub");
        std::fs::create_dir_all(&backup_sub).unwrap();
        std::fs::write(tmp.path().join("backup").join("old.txt"), b"old").unwrap();
        std::fs::write(backup_sub.join("deep.log"), b"deep").unwrap();

        let pruned = std::sync::Arc::new(PrunedPaths::default());
        let mut filter = FileFilter::default();
        filter.exclude_files.push("*.log".to_string());
        filter.pruned = Some(std::sync::Arc::clone(&pruned));

        let enumerator =
            FileEnumerator::new(filter).with_excluded_subtree(Some(PathBuf::from("backup")));
        let entries = enumerator.enumerate_local(tmp.path()).unwrap();

        let rels: Vec<PathBuf> = entries.into_iter().map(|e| e.relative_path).collect();
        assert_eq!(rels, vec![PathBuf::from("keep.txt")]);
        // Only the top-level `ignored.log` is recorded in `pruned_paths`;
        // `backup` and `backup/sub/deep.log` were skipped before filter/pruned tracking.
        assert_eq!(pruned.take(), vec!["ignored.log".to_string()]);
    }

    /// cr-ecm11-1: a retry's mark for the source itself is answered by a
    /// root that is a file, and by NOTHING in a root that is a directory —
    /// not by an entry of the name the file had. With `Report.txt`
    /// replaced by a directory holding another `Report.txt`, the retry
    /// asked for the name, was given the inner file, and wrote it to
    /// `out/Report.txt/Report.txt`.
    #[test]
    fn the_source_itself_is_not_an_entry_of_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Report.txt");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("Report.txt"), b"another file").unwrap();
        std::fs::write(root.join("sub/Report.txt"), b"another file").unwrap();
        let visited = |names: &[&str]| -> Vec<PathBuf> {
            let mut filter = FileFilter::default();
            filter.files_from = Some(names.iter().map(PathBuf::from).collect());
            let mut seen = Vec::new();
            FileEnumerator::new(filter)
                .enumerate_local_streaming(&root, |entry| {
                    if matches!(entry.kind, EntryKind::File { .. }) {
                        seen.push(entry.relative_path.clone());
                    }
                    Ok(())
                })
                .unwrap();
            seen
        };
        assert_eq!(visited(&[""]), Vec::<PathBuf>::new());
        // A name still names the entry of that name.
        assert_eq!(visited(&["Report.txt"]), [PathBuf::from("Report.txt")]);
    }

    /// cr-ecm9-3: a root that is one file is filtered under the file's own
    /// name — by a list, by a rule that names it, in either case mode —
    /// and emitted under the empty relative path. Asked about the empty
    /// path, a list of names never held it and a rule naming it never
    /// matched, so `check` saw the file a `copy` of the same source and
    /// options left out, and missed the one a `copy` took.
    #[test]
    fn a_root_that_is_one_file_is_filtered_by_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Report.txt");
        std::fs::write(&root, b"x").unwrap();
        let visited = |filter: FileFilter| -> Vec<PathBuf> {
            let mut seen = Vec::new();
            FileEnumerator::new(filter)
                .enumerate_local_streaming(&root, |entry| {
                    seen.push(entry.relative_path.clone());
                    Ok(())
                })
                .unwrap();
            seen
        };
        let emitted = vec![PathBuf::new()];
        assert_eq!(visited(FileFilter::default()), emitted);
        let listing = |names: &[&str]| {
            let mut filter = FileFilter::default();
            filter.files_from = Some(names.iter().map(PathBuf::from).collect());
            filter
        };
        assert_eq!(
            visited(listing(&["Report.txt"])),
            emitted,
            "listed by its name"
        );
        assert_eq!(visited(listing(&["other.txt"])), Vec::<PathBuf>::new());
        assert_eq!(visited(listing(&[])), Vec::<PathBuf>::new());
        // cr-ecm11-1: and by a retry's mark for the source itself.
        assert_eq!(visited(listing(&[""])), emitted, "listed as itself");
        let excluding = |pattern: &str, ignore_case: bool| {
            let mut filter = FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            filter.ignore_case = ignore_case;
            filter
        };
        for (pattern, ignore_case, left_out) in [
            ("./Report.txt", false, true),
            ("./report.txt", false, false),
            ("./report.txt", true, true),
            ("Report.txt", false, true),
            ("*.txt", false, true),
            ("other.txt", true, false),
        ] {
            assert_eq!(
                visited(excluding(pattern, ignore_case)).is_empty(),
                left_out,
                "--exclude {pattern}, ignore_case {ignore_case}"
            );
        }
        let including = |pattern: &str| {
            let mut filter = FileFilter::default();
            filter.include_files = vec![pattern.to_string()];
            filter
        };
        assert_eq!(visited(including("Report.txt")), emitted);
        assert_eq!(visited(including("*.md")), Vec::<PathBuf>::new());
    }
}

/// TREE_FIDELITY D2 (slice 2): the walk by descriptor — the race it closes,
/// what it gives against the walk by path, and the descriptors it holds.
#[cfg(all(test, unix))]
pub(crate) mod walk_by_descriptor_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    use std::sync::{Arc, Mutex};

    /// Test helper: before the walk enters `root/name`, it is moved to
    /// `aside` — outside the source — and a link to `to` put in its place:
    /// the race the walk by descriptor closes, made certain. Once, however
    /// many walks meet it.
    pub(crate) fn exchange_for_a_link_before_it_is_entered(
        root: &Path,
        name: &str,
        aside: &Path,
        to: &Path,
    ) -> impl Drop {
        let (at, aside, to) = (root.join(name), aside.to_path_buf(), to.to_path_buf());
        let once = std::sync::Once::new();
        crate::held::before_entering_under(root, move |entering| {
            if entering != at {
                return;
            }
            once.call_once(|| {
                if std::fs::symlink_metadata(&at).is_ok_and(|found| found.is_dir()) {
                    std::fs::rename(&at, &aside).expect("move the directory aside");
                    symlink(&to, &at).expect("a link in its place");
                }
            });
        })
    }

    /// Test helper: before the walk enters `root/entering`, the directory
    /// `root/name` — on the way to it, entered already — is moved to `aside`
    /// and a link to `to` put in its place.
    pub(crate) fn exchange_above_for_a_link(
        root: &Path,
        entering: &str,
        name: &str,
        aside: &Path,
        to: &Path,
    ) -> impl Drop {
        let (entering, at, aside, to) = (
            root.join(entering),
            root.join(name),
            aside.to_path_buf(),
            to.to_path_buf(),
        );
        let once = std::sync::Once::new();
        crate::held::before_entering_under(root, move |now| {
            if now != entering {
                return;
            }
            once.call_once(|| {
                std::fs::rename(&at, &aside).expect("move the directory aside");
                symlink(&to, &at).expect("a link in its place");
            });
        })
    }

    /// Every entry a walk gave, with every fact, in order — and what it
    /// said and pruned.
    #[derive(Debug, PartialEq)]
    pub(crate) struct Walked {
        pub(crate) entries: Vec<(PathBuf, PathBuf, String, EntryMetadata)>,
        pub(crate) errors: Vec<(
            String,
            Option<io::ErrorKind>,
            String,
            Option<PathBuf>,
            String,
            bool,
        )>,
        pub(crate) reread: Vec<PathBuf>,
        pub(crate) pruned: Vec<String>,
        /// TREE_FIDELITY D4 (slice 3): each directory the walk left, in
        /// order — how many entries it had given by then, the directory,
        /// whether it was physically empty and whether it was read whole.
        pub(crate) left: Vec<(usize, PathBuf, bool, bool)>,
        /// TREE_FIDELITY D9 (slice 4): each entry the walk did not carry
        /// that the run selects by name, in order, by its name and kind.
        pub(crate) passed_over: Vec<crate::generated::NotCarriedEntry>,
    }

    impl Walked {
        pub(crate) fn names(&self) -> Vec<PathBuf> {
            self.entries.iter().map(|entry| entry.1.clone()).collect()
        }
    }

    fn kind_of(kind: &EntryKind) -> String {
        match kind {
            EntryKind::File { size } => format!("file {size}"),
            EntryKind::Directory => "directory".to_string(),
            EntryKind::Symlink { target } => format!("link {target:?}"),
            EntryKind::Link { target, points_to } => {
                format!("carried link {target:?} {points_to:?}")
            }
        }
    }

    /// A walk's ending error, as it can be compared: its words and the
    /// system's kind beneath them.
    type Ended = (String, Option<io::ErrorKind>);

    /// `enumerator`'s walk of `root` — by path, or by descriptor — and its
    /// whole record. `filter` is made again for each walk, with a recorder
    /// of what it prunes of its own.
    pub(crate) fn walked(
        enumerator: &FileEnumerator,
        root: &Path,
        by_path: bool,
    ) -> std::result::Result<Walked, Ended> {
        let pruned = Arc::new(PrunedPaths::default());
        let passed_over = Arc::new(crate::not_carried::PassedOver::default());
        let mut enumerator = enumerator.clone();
        enumerator.filter = enumerator.filter.clone_without_cache();
        enumerator.filter.pruned = Some(Arc::clone(&pruned));
        enumerator.passed_over = Some(Arc::clone(&passed_over));
        let entries = std::cell::RefCell::new(Vec::new());
        let left = std::cell::RefCell::new(Vec::new());
        let visit = |entry: EnumeratedEntry, _: &EntryOpener<'_>| {
            entries.borrow_mut().push((
                entry.absolute_path,
                entry.relative_path,
                kind_of(&entry.kind),
                entry.metadata,
            ));
            Ok(())
        };
        let leave = |done: DirectoryLeft<'_>| {
            left.borrow_mut().push((
                entries.borrow().len(),
                done.rel.to_path_buf(),
                done.physically_empty,
                done.read_whole,
            ));
            Ok(())
        };
        let outcome = if by_path {
            enumerator.walk_by_path(root, None, visit, leave)
        } else {
            enumerator.walk_held(root, None, visit, leave)
        };
        let entries = entries.into_inner();
        let left = left.into_inner();
        let outcome = outcome.map_err(|ended| {
            let kind = ended
                .chain()
                .find_map(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind);
            (format!("{ended:#}"), kind)
        })?;
        Ok(Walked {
            entries,
            errors: outcome
                .suppressed_errors
                .into_iter()
                .map(|error| {
                    (
                        error.path,
                        error.kind,
                        error.message,
                        error.relative_path,
                        error.cause,
                        error.of_entry,
                    )
                })
                .collect(),
            reread: outcome.reread_seen,
            pruned: pruned.take(),
            left,
            passed_over: passed_over.take().0,
        })
    }

    /// Whether this process can be refused a look (a privileged one is
    /// not).
    fn refusals_hold(at: &Path) -> bool {
        std::fs::create_dir_all(at.join("probe")).unwrap();
        std::fs::write(at.join("probe/f"), b"").unwrap();
        std::fs::set_permissions(at.join("probe"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let held = std::fs::symlink_metadata(at.join("probe/f")).is_err();
        std::fs::set_permissions(at.join("probe"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(at.join("probe")).unwrap();
        held
    }

    /// Modes put back when a test ends, so its tree can be removed.
    pub(crate) struct Restore(Vec<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    fn write(path: &Path, size: usize) {
        std::fs::write(path, vec![b'x'; size]).unwrap();
    }

    /// Both times of the entry at `path` ITSELF — a link's own, never
    /// its target's: `seconds` since 1970 and `nanos` forward from them.
    fn written(path: &Path, seconds: i64, nanos: u32) {
        let at = crate::wire_metadata::system_time_of(seconds)
            + std::time::Duration::from_nanos(u64::from(nanos));
        std::fs::set_times_nofollow(
            path,
            std::fs::FileTimes::new().set_accessed(at).set_modified(at),
        )
        .unwrap();
    }

    /// A tree of every kind of thing the walk meets: wide, deep past the
    /// bound, empty directories, links of each sort, a FIFO, a socket,
    /// names that are not text, times before 1970 and with nanoseconds, a
    /// directory that cannot be read and one whose entries cannot be looked
    /// at. Returns the modes to put back.
    pub(crate) fn every_kind_of_tree(root: &Path, outside: &Path) -> Restore {
        std::fs::create_dir_all(root).unwrap();
        std::fs::create_dir_all(outside).unwrap();
        write(&outside.join("secret.txt"), 7);
        // Wide: more than one read of the listing.
        std::fs::create_dir_all(root.join("wide")).unwrap();
        for index in 0..3000 {
            write(&root.join(format!("wide/f{index:04}.dat")), index % 97);
        }
        // Deep, past the bound, with entries left at each level.
        let mut here = root.join("deep");
        for level in 0..24 {
            std::fs::create_dir_all(here.join("side")).unwrap();
            write(&here.join(format!("a{level}.txt")), level * 3);
            write(&here.join("side/g.log"), level);
            write(&here.join(format!("z{level}.bin")), level * 5 + 1);
            std::fs::create_dir_all(here.join(format!("e{level}"))).unwrap();
            here = here.join(format!("l{level}"));
        }
        std::fs::create_dir_all(&here).unwrap();
        write(&here.join("bottom.txt"), 11);
        // Empty directories, one inside another.
        std::fs::create_dir_all(root.join("empty/inner")).unwrap();
        // Links.
        write(&root.join("target.txt"), 20);
        symlink("target.txt", root.join("to-file")).unwrap();
        symlink("wide", root.join("to-dir")).unwrap();
        symlink("nothing-here", root.join("dangling")).unwrap();
        symlink(outside, root.join("out")).unwrap();
        // A FIFO and a socket.
        let fifo = std::ffi::CString::new(root.join("pipe").into_os_string().into_vec()).unwrap();
        // SAFETY: a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        let _socket = std::os::unix::net::UnixListener::bind(root.join("sock"));
        // Names that are not text (a filesystem that holds only text
        // refuses them: then there are none).
        let raw = root.join(OsStr::from_bytes(b"caf\xe9.txt"));
        let _ = std::fs::write(&raw, b"raw bytes");
        let raw_dir = root.join(OsStr::from_bytes(b"d\xff"));
        if std::fs::create_dir(&raw_dir).is_ok() {
            write(&raw_dir.join("in.txt"), 4);
        }
        // Times: long ago, before 1970, with nanoseconds, in the future.
        std::fs::create_dir_all(root.join("times")).unwrap();
        for (name, seconds, nanos) in [
            ("old.txt", 1_000_000_000, 0),
            ("before-1970.txt", -86_400 * 3, 500_000_000),
            ("nanos.txt", 1_700_000_000, 123_456_789),
            ("future.txt", 4_000_000_000, 1),
        ] {
            let at = root.join("times").join(name);
            write(&at, 30);
            written(&at, seconds, nanos);
        }
        for (name, days) in [("day.log", 1), ("week.log", 7), ("year.log", 365)] {
            let at = root.join("times").join(name);
            write(&at, 40);
            let then = SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
            std::fs::set_times(&at, std::fs::FileTimes::new().set_modified(then)).unwrap();
        }
        // A file of several names.
        std::fs::hard_link(root.join("target.txt"), root.join("times/second-name.txt")).unwrap();
        // A directory that cannot be read, and one whose entries cannot be
        // looked at.
        std::fs::create_dir_all(root.join("locked/below")).unwrap();
        write(&root.join("locked/f.txt"), 3);
        std::fs::create_dir_all(root.join("half/sub")).unwrap();
        write(&root.join("half/f.txt"), 3);
        write(&root.join("half/x.log"), 3);
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        std::fs::set_permissions(root.join("half"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        Restore(vec![root.join("locked"), root.join("half")])
    }

    /// The filters a run can walk with — each walked both ways.
    pub(crate) fn every_filter() -> Vec<(&'static str, FileFilter)> {
        let mut filters = vec![("none", FileFilter::default())];
        let mut including = FileFilter::default();
        including.include_files = vec!["*.txt".into()];
        filters.push(("include *.txt", including));
        let mut excluding = FileFilter::default();
        excluding.exclude_files = vec!["*.log".into(), "deep/l0/l1".into(), "./wide".into()];
        excluding.exclude_dirs = vec!["e*".into()];
        filters.push(("excludes", excluding));
        let mut sized = FileFilter::default();
        sized.min_size = Some(10);
        sized.max_size = Some(50);
        filters.push(("sizes", sized));
        let mut aged = FileFilter::default();
        aged.min_age = Some(std::time::Duration::from_secs(3 * 86_400));
        aged.max_age = Some(std::time::Duration::from_secs(30 * 86_400));
        aged.reference_time = Some(SystemTime::now());
        filters.push(("ages", aged));
        let mut listed = FileFilter::default();
        listed.files_from = Some(
            [
                "target.txt",
                "deep/l0/a1.txt",
                "times/old.txt",
                "half/f.txt",
                "locked/f.txt",
                "missing.txt",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        );
        filters.push(("a list", listed));
        let mut rereading = FileFilter::default();
        rereading.files_from = Some(
            ["deep/l0", "times/nanos.txt"]
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        );
        rereading.files_from_exact = true;
        rereading.files_from_unread = ["deep/l0"].into_iter().map(PathBuf::from).collect();
        rereading.exclude_files = vec!["side".into()];
        filters.push(("a retry's list", rereading));
        let mut selected = FileFilter::default();
        selected.exclude_files = vec!["*.bin".into()];
        let mut selection = FileFilter::default();
        selection.files_from = Some(
            ["half/f.txt", "deep/l0/z1.bin"]
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        );
        selected.selection = Some(Arc::new(selection));
        filters.push(("a selection", selected));
        let mut folded = FileFilter::default();
        folded.exclude_files = vec!["WIDE".into(), "*.LOG".into()];
        folded.ignore_case = true;
        filters.push(("ignoring case", folded));
        filters
    }

    /// The differential guard: wherever nothing is exchanged while it
    /// walks, the walk by descriptor gives exactly what the walk by path
    /// gives — the same entries in the same order, each with its path, its
    /// relative path, its kind (a file's size, a link's target) and every
    /// fact of its look (length, time to the nanosecond, mode, device,
    /// number, names, change time); the same errors, each with its path,
    /// kind, words, entry and whether it was the entry's own look; the same
    /// entries a retry's list reads again; the same pruned paths — under
    /// every filter, with links given and not, with a subtree left out,
    /// with the bound at its least and at its own, and for every kind of
    /// root.
    #[test]
    fn the_walk_by_descriptor_gives_what_the_walk_by_path_gives() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (root, outside) = (base.join("tree"), base.join("outside"));
        let _restore = every_kind_of_tree(&root, &outside);
        let refused = refusals_hold(base);
        let mut compared = 0usize;
        // TREE_FIDELITY D2 (slice 5): and with links carried as links.
        let ways = [(false, false), (true, false), (false, true)];
        for (name, filter) in every_filter() {
            for (include_symlinks, carrying_links) in ways {
                for excluded in [None, Some(PathBuf::from("deep/l0/l1/l2"))] {
                    for holds in [2, 3, WALK_HOLDS] {
                        let enumerator = FileEnumerator::new(filter.clone_without_cache())
                            .include_symlinks(include_symlinks)
                            .carrying_links(carrying_links)
                            .with_excluded_subtree(excluded.clone())
                            .holding_at_most(holds);
                        let by_path = walked(&enumerator, &root, true);
                        let held = walked(&enumerator, &root, false);
                        let case = format!(
                            "{name}, links {include_symlinks}, carried {carrying_links}, left out \
                             {excluded:?}, holding {holds}"
                        );
                        assert_eq!(held, by_path, "{case}");
                        let walked = by_path.unwrap_or_else(|ended| panic!("{case}: {ended:?}"));
                        if name == "none" {
                            assert!(walked.entries.len() > 3000, "{case}: the tree was walked");
                            assert_eq!(
                                walked
                                    .errors
                                    .iter()
                                    .any(|error| error.3 == Some(PathBuf::from("locked"))
                                        && !error.5),
                                refused,
                                "{case}: the unreadable directory is said"
                            );
                            assert_eq!(
                                walked
                                    .errors
                                    .iter()
                                    .any(|error| error.3 == Some(PathBuf::from("half/f.txt"))
                                        && error.5),
                                refused,
                                "{case}: the entry that cannot be looked at is said"
                            );
                        }
                        compared += 1;
                    }
                }
            }
        }
        assert_eq!(compared, every_filter().len() * ways.len() * 2 * 3);

        // A filesystem whose listings say no entry's kind: every entry is
        // looked at to know it, and the walk gives the same — save where
        // that look fails, which the walk by path, told the kind here, does
        // not meet (`half` left out of these walks; below).
        crate::held::NO_KIND_LISTED.with(|none| none.set(true));
        for (name, filter) in every_filter().into_iter().take(3) {
            for (include_symlinks, carrying_links) in ways {
                let mut filter = filter.clone_without_cache();
                filter.exclude_dirs.push("half".into());
                let enumerator = FileEnumerator::new(filter)
                    .include_symlinks(include_symlinks)
                    .carrying_links(carrying_links)
                    .holding_at_most(3);
                let by_path = walked(&enumerator, &root, true);
                let held = walked(&enumerator, &root, false);
                assert_eq!(
                    held, by_path,
                    "no kind listed: {name}, links {include_symlinks}, carried {carrying_links}"
                );
            }
        }
        // An entry whose kind is not listed and whose look fails is said as
        // the walk by path says one on such a filesystem: an error of the
        // entry's place in its directory's listing (walkdir's), not of its
        // own look.
        if refused {
            let unknown =
                walked(&FileEnumerator::new(FileFilter::default()), &root, false).unwrap();
            let half: Vec<(Option<PathBuf>, bool)> = unknown
                .errors
                .iter()
                .filter(|error| error.3.as_ref().is_some_and(|rel| rel.starts_with("half")))
                .map(|error| (error.3.clone(), error.5))
                .collect();
            let mut half = half;
            half.sort();
            assert_eq!(
                half,
                ["half/f.txt", "half/sub", "half/x.log"]
                    .map(|rel| (Some(PathBuf::from(rel)), false)),
                "no kind listed"
            );
        }
        crate::held::NO_KIND_LISTED.with(|none| none.set(false));

        // Every kind of root.
        let file = root.join("target.txt");
        let to_dir = base.join("to-tree");
        symlink(&root, &to_dir).unwrap();
        let to_file = base.join("to-file");
        symlink(&file, &to_file).unwrap();
        let dangling = base.join("dangling");
        symlink(base.join("nothing"), &dangling).unwrap();
        let shut = base.join("shut");
        std::fs::create_dir_all(&shut).unwrap();
        write(&shut.join("f.txt"), 1);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _shut = Restore(vec![shut.clone()]);
        for (case, at) in [
            ("a root that is one file", file.clone()),
            ("a root typed as a link to a directory", to_dir.clone()),
            ("a root typed as a link to a file", to_file.clone()),
            ("a root that is a dangling link", dangling.clone()),
            ("a root that is not there", base.join("missing")),
            ("a root that cannot be read", shut.clone()),
            ("a root that is a FIFO", root.join("pipe")),
            (
                "a root typed with a slash after it",
                PathBuf::from(format!("{}/", root.join("wide").display())),
            ),
        ] {
            for answering in [None, Some(std::ffi::OsString::from("Other.txt"))] {
                let mut listed = FileFilter::default();
                listed.files_from = Some(["Other.txt"].into_iter().map(PathBuf::from).collect());
                for filter in [FileFilter::default(), listed] {
                    let enumerator = FileEnumerator::new(filter).answering_to(answering.clone());
                    let by_path = walked(&enumerator, &at, true);
                    let held = walked(&enumerator, &at, false);
                    assert_eq!(held, by_path, "{case}, answering to {answering:?}");
                }
            }
        }
        // And the two that end a walk end both, with the system's kind.
        assert!(walked(
            &FileEnumerator::new(FileFilter::default()),
            &base.join("missing"),
            false
        )
        .is_err());
        if refused {
            let ended = walked(&FileEnumerator::new(FileFilter::default()), &shut, false)
                .expect_err("a root that cannot be read ends the walk");
            assert_eq!(ended.1, Some(io::ErrorKind::PermissionDenied), "{ended:?}");
        }
        // A root that is one file gives itself, both ways.
        assert_eq!(
            walked(&FileEnumerator::new(FileFilter::default()), &file, false)
                .unwrap()
                .names(),
            [PathBuf::new()]
        );
    }

    /// TREE_FIDELITY D9 (slice 4): the walk records every entry below its
    /// root that it does not carry — each link (where links are not given),
    /// FIFO and socket, by its exact name and its kind — and only those the
    /// run selects by name: an exclude leaves one out, a size bound takes
    /// none of them. Walked by path and by descriptor alike, and on a
    /// filesystem whose listing types no entry, where the look's mode says
    /// what it is. Where links are given, a link is no such entry.
    #[test]
    fn the_walk_records_what_it_does_not_carry_by_kind_and_name() {
        use crate::not_carried::NotCarriedKind as K;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        std::fs::create_dir_all(root.join("d")).unwrap();
        write(&root.join("d/f.txt"), 3);
        let fifo = |path: &Path| {
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        };
        fifo(&root.join("pipe"));
        fifo(&root.join("d/inner.p"));
        fifo(&root.join("skip.p"));
        let _socket = std::os::unix::net::UnixListener::bind(root.join("sock")).unwrap();
        symlink("d/f.txt", root.join("to-file")).unwrap();
        symlink("d", root.join("to-dir")).unwrap();
        symlink("nothing", root.join("dangling")).unwrap();
        let raw = root.join(OsStr::from_bytes(b"p\xff"));
        let raw_made = std::ffi::CString::new(raw.as_os_str().as_bytes())
            .ok()
            .is_some_and(|name| unsafe { libc::mkfifo(name.as_ptr(), 0o644) } == 0);
        let recorded = |walked: &Walked| {
            let mut recorded: Vec<(String, Option<Vec<u8>>, i32)> = walked
                .passed_over
                .iter()
                .map(|entry| {
                    (
                        entry.relative_path.clone(),
                        entry.raw_relative_path.clone(),
                        entry.kind,
                    )
                })
                .collect();
            recorded.sort();
            recorded
        };
        let mut expected: Vec<(String, Option<Vec<u8>>, i32)> = [
            ("d/inner.p", K::Fifo),
            ("dangling", K::Link),
            ("pipe", K::Fifo),
            ("skip.p", K::Fifo),
            ("sock", K::Socket),
            ("to-dir", K::Link),
            ("to-file", K::Link),
        ]
        .into_iter()
        .map(|(name, kind)| (name.to_string(), None, kind.to_wire() as i32))
        .collect();
        if raw_made {
            expected.push((
                "p\u{fffd}".to_string(),
                Some(b"p\xff".to_vec()),
                K::Fifo.to_wire() as i32,
            ));
        }
        expected.sort();
        let mut filtered = FileFilter::default();
        filtered.exclude_files = vec!["skip.*".into()];
        filtered.min_size = Some(1_000_000);
        let without_skip: Vec<_> = expected
            .iter()
            .filter(|(name, _, _)| name != "skip.p")
            .cloned()
            .collect();
        for no_kind_listed in [false, true] {
            crate::held::NO_KIND_LISTED.with(|none| none.set(no_kind_listed));
            for by_path in [true, false] {
                let case = format!("by path {by_path}, no kind listed {no_kind_listed}");
                let all =
                    walked(&FileEnumerator::new(FileFilter::default()), &root, by_path).unwrap();
                assert_eq!(recorded(&all), expected, "{case}");
                let some = walked(
                    &FileEnumerator::new(filtered.clone_without_cache()),
                    &root,
                    by_path,
                )
                .unwrap();
                assert_eq!(recorded(&some), without_skip, "{case}: by name, not size");
                let links = walked(
                    &FileEnumerator::new(FileFilter::default()).include_symlinks(true),
                    &root,
                    by_path,
                )
                .unwrap();
                assert!(
                    recorded(&links)
                        .iter()
                        .all(|(_, _, kind)| *kind != K::Link.to_wire() as i32),
                    "{case}: a link given is not passed over"
                );
            }
        }
        crate::held::NO_KIND_LISTED.with(|none| none.set(false));
    }

    /// TREE_FIDELITY D9 (slice 4): what a look's whole mode says an entry is
    /// that is no file, directory or link.
    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn a_special_files_kind_is_read_from_its_mode() {
        use crate::listing::Kind;
        for (mode, kind) in [
            (libc::S_IFIFO as u32 | 0o644, Kind::Fifo),
            (libc::S_IFSOCK as u32 | 0o755, Kind::Socket),
            (libc::S_IFCHR as u32 | 0o600, Kind::CharDevice),
            (libc::S_IFBLK as u32 | 0o660, Kind::BlockDevice),
            (0o170000 & !(libc::S_IFMT as u32) | 0o644, Kind::Other),
        ] {
            assert_eq!(special_kind(mode), kind, "{mode:o}");
        }
    }

    /// The tree of a source `src` holding `good.txt`, `d/f.txt` (six
    /// bytes) and `d/in/g.txt`; and outside it `outside/` holding a
    /// `f.txt` of nine bytes, `in/g.txt` and `secret.txt` — the same names,
    /// other sizes, and one more.
    fn raced_tree() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (src, outside, aside) = (base.join("src"), base.join("outside"), base.join("aside"));
        std::fs::create_dir_all(src.join("d/in")).unwrap();
        std::fs::create_dir_all(outside.join("in")).unwrap();
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(src.join("good.txt"), b"good").unwrap();
        std::fs::write(src.join("d/f.txt"), b"inside").unwrap();
        std::fs::write(src.join("d/in/g.txt"), b"in").unwrap();
        std::fs::write(outside.join("f.txt"), b"OUTSIDE!!").unwrap();
        std::fs::write(outside.join("in/g.txt"), b"OUTSIDE").unwrap();
        std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
        (tmp, src, outside, aside)
    }

    /// Nothing listed is of what lies outside: no name only it has, no
    /// size only its files have.
    fn nothing_from_outside(walked: &Walked, case: &str) {
        for (_, rel, kind, metadata) in &walked.entries {
            assert!(
                rel.file_name() != Some(OsStr::new("secret.txt")),
                "{case}: {rel:?}, a name only the tree outside has, was listed"
            );
            assert!(
                !matches!(metadata.len(), 9 | 7) || !kind.starts_with("file"),
                "{case}: {rel:?} has the size of a file outside"
            );
        }
    }

    /// The race: a directory the walk listed, exchanged for a link out of
    /// the source after its parent was read and before it is entered, is a
    /// link when the walk reaches it — not entered, and nothing beneath
    /// what it points to is listed. The control, nothing exchanged, lists
    /// every entry. Walked by path, the tree outside was listed as `d`'s.
    #[test]
    fn a_directory_exchanged_for_a_link_before_it_is_entered_is_not_walked_through() {
        let enumerator = FileEnumerator::new(FileFilter::default());
        let (_tmp, src, _, _) = raced_tree();
        let control = walked(&enumerator, &src, false).unwrap();
        let mut names = control.names();
        names.sort();
        assert_eq!(
            names,
            ["d", "d/f.txt", "d/in", "d/in/g.txt", "good.txt"].map(PathBuf::from),
            "nothing exchanged: every entry"
        );

        let (_tmp, src, outside, aside) = raced_tree();
        let _seam = exchange_for_a_link_before_it_is_entered(&src, "d", &aside.join("d"), &outside);
        let raced = walked(&enumerator, &src, false).unwrap();
        assert!(
            std::fs::symlink_metadata(src.join("d")).is_ok_and(|d| d.is_symlink()),
            "the seam ran"
        );
        nothing_from_outside(&raced, "exchanged before it is entered");
        let mut names = raced.names();
        names.sort();
        assert_eq!(names, ["d", "good.txt"].map(PathBuf::from));
        assert!(
            raced.errors.is_empty(),
            "a link is no failure: {:?}",
            raced.errors
        );
        // TREE_FIDELITY D9 (slice 4): and it is the link it became — not
        // carried, said and counted as one (ledger C80). Nothing exchanged,
        // nothing is.
        assert!(control.passed_over.is_empty(), "{:?}", control.passed_over);
        assert_eq!(
            raced
                .passed_over
                .iter()
                .map(|entry| (entry.relative_path.as_str(), entry.kind))
                .collect::<Vec<_>>(),
            [(
                "d",
                crate::not_carried::NotCarriedKind::Link.to_wire() as i32
            )],
            "the directory become a link is a link not carried"
        );
    }

    /// The same at an inner component: the walk is in `d/in`'s parent when
    /// `d` — entered already — is exchanged for a link out. What the walk
    /// holds is what it read; nothing of what the link leads to is listed,
    /// and every fact is the one inside. Walked by path, `d/in` was entered
    /// through the link.
    #[test]
    fn a_directory_above_exchanged_for_a_link_is_not_walked_through() {
        let enumerator = FileEnumerator::new(FileFilter::default());
        let (_tmp, src, outside, aside) = raced_tree();
        let _seam = exchange_above_for_a_link(&src, "d/in", "d", &aside.join("d"), &outside);
        let raced = walked(&enumerator, &src, false).unwrap();
        assert!(
            std::fs::symlink_metadata(src.join("d")).is_ok_and(|d| d.is_symlink()),
            "the seam ran"
        );
        nothing_from_outside(&raced, "exchanged above");
        let sizes: Vec<(PathBuf, u64)> = raced
            .entries
            .iter()
            .filter(|entry| entry.2.starts_with("file"))
            .map(|entry| (entry.1.clone(), entry.3.len()))
            .collect();
        for (rel, size) in sizes {
            let expected = match rel.to_str() {
                Some("good.txt") => 4,
                Some("d/f.txt") => 6,
                Some("d/in/g.txt") => 2,
                other => panic!("{other:?} was listed"),
            };
            assert_eq!(size, expected, "{rel:?}: a fact of what lies outside");
        }
    }

    /// Exchanged twice — for a link just before the walk opens it, and
    /// back just after — the directory is never walked through: the open
    /// met the link and refused it, and what stands there after is a
    /// directory the walk could not read, said as such. Looked at by its
    /// path before and after the open, the link passes both looks.
    #[test]
    fn a_directory_exchanged_for_a_link_and_back_is_not_walked_through() {
        let enumerator = FileEnumerator::new(FileFilter::default());
        let (_tmp, src, outside, aside) = raced_tree();
        let (at, saved) = (src.join("d"), aside.join("d"));
        let exchanged = Arc::new(Mutex::new(false));
        let _there = {
            let (at, saved, outside, exchanged) = (
                at.clone(),
                saved.clone(),
                outside.clone(),
                Arc::clone(&exchanged),
            );
            crate::held::before_entering_under(&src, move |entering| {
                let mut exchanged = exchanged.lock().unwrap();
                if entering == at && !*exchanged {
                    std::fs::rename(&at, &saved).unwrap();
                    symlink(&outside, &at).unwrap();
                    *exchanged = true;
                }
            })
        };
        let restored = Arc::new(Mutex::new(false));
        let _back = {
            let (at, saved, exchanged, restored) = (
                at.clone(),
                saved.clone(),
                Arc::clone(&exchanged),
                Arc::clone(&restored),
            );
            crate::held::after_entering_under(&src, move |entered| {
                let mut restored = restored.lock().unwrap();
                if entered == at && *exchanged.lock().unwrap() && !*restored {
                    std::fs::remove_file(&at).unwrap();
                    std::fs::rename(&saved, &at).unwrap();
                    *restored = true;
                }
            })
        };
        let raced = walked(&enumerator, &src, false).unwrap();
        assert!(*restored.lock().unwrap(), "the seam ran, both ways");
        assert!(
            std::fs::symlink_metadata(&at).is_ok_and(|d| d.is_dir()),
            "a directory stands there again"
        );
        nothing_from_outside(&raced, "exchanged and back");
        let mut names = raced.names();
        names.sort();
        assert_eq!(names, ["d", "good.txt"].map(PathBuf::from));
        assert_eq!(
            raced
                .errors
                .iter()
                .map(|error| (error.3.clone(), error.5))
                .collect::<Vec<_>>(),
            [(Some(PathBuf::from("d")), false)],
            "the directory it could not read is said"
        );
    }

    /// A directory gone between its parent's listing and the walk's entering
    /// it is that directory's failure — said as one the walk could not
    /// read, of the kind the system gave — and the rest is walked; where
    /// the run selects nothing at or below it, it is no failure and is
    /// left out (unselected-vanished-blocks). The control, nothing gone,
    /// walks it.
    #[test]
    fn a_directory_gone_before_it_is_entered_is_its_own_failure() {
        for (gone, selecting) in [(false, true), (true, true), (true, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join("d")).unwrap();
            write(&root.join("d/f.txt"), 1);
            write(&root.join("keep.txt"), 1);
            let _seam = gone.then(|| {
                let at = root.join("d");
                crate::held::before_entering_under(&root, move |entering| {
                    if entering == at {
                        let _ = std::fs::remove_dir_all(&at);
                    }
                })
            });
            let mut filter = FileFilter::default();
            let mut selection = FileFilter::default();
            selection.files_from = Some(
                [if selecting { "d/f.txt" } else { "keep.txt" }]
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
            );
            filter.selection = Some(Arc::new(selection));
            let walked = walked(&FileEnumerator::new(filter), &root, false).unwrap();
            let case = format!("gone {gone}, selecting below it {selecting}");
            let mut names = walked.names();
            names.sort();
            if !gone {
                assert_eq!(
                    names,
                    ["d", "d/f.txt", "keep.txt"].map(PathBuf::from),
                    "{case}"
                );
                assert!(walked.errors.is_empty(), "{case}");
                continue;
            }
            assert_eq!(names, ["d", "keep.txt"].map(PathBuf::from), "{case}");
            let failed: Vec<(Option<PathBuf>, Option<io::ErrorKind>, bool)> = walked
                .errors
                .iter()
                .map(|error| (error.3.clone(), error.1, error.5))
                .collect();
            if selecting {
                assert_eq!(
                    failed,
                    [(
                        Some(PathBuf::from("d")),
                        Some(io::ErrorKind::NotFound),
                        false
                    )],
                    "{case}"
                );
            } else {
                assert!(failed.is_empty(), "{case}: {failed:?}");
                assert_eq!(walked.pruned, ["d"], "{case}");
            }
        }
    }

    /// A listing the system refuses partway is said as the walk by path
    /// says it — without the directory it was reading, so nothing on that
    /// side is taken to have been seen whole — and the rest is walked.
    #[test]
    fn a_listing_refused_partway_is_said_without_a_place() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("bad")).unwrap();
        std::fs::create_dir_all(root.join("good")).unwrap();
        write(&root.join("bad/f.txt"), 1);
        write(&root.join("good/g.txt"), 1);
        crate::held::LISTING_FAILS_IN
            .with(|failing| *failing.borrow_mut() = Some(root.join("bad")));
        let walked = walked(&FileEnumerator::new(FileFilter::default()), &root, false);
        crate::held::LISTING_FAILS_IN.with(|failing| *failing.borrow_mut() = None);
        let walked = walked.unwrap();
        let mut names = walked.names();
        names.sort();
        assert_eq!(names, ["bad", "good", "good/g.txt"].map(PathBuf::from));
        assert_eq!(
            walked.errors,
            [(
                "<unknown>".to_string(),
                Some(io::Error::from_raw_os_error(libc::EIO).kind()),
                io::Error::from_raw_os_error(libc::EIO).to_string(),
                None,
                io::Error::from_raw_os_error(libc::EIO).to_string(),
                false
            )]
        );
    }

    /// The bound, past it: a directory the walk let go at the bound, with
    /// entries of it still to be walked, is reached again from the root —
    /// never through a link, and only while it is the directory the walk
    /// was reading. Exchanged meanwhile for a link out, or for another
    /// directory, it is said to be a directory the walk could not read
    /// whole, and nothing of what took its place is listed. The control,
    /// nothing exchanged, walks it whole.
    #[test]
    fn a_directory_let_go_at_the_bound_is_reached_again_only_as_itself() {
        for exchange in ["nothing", "a link", "another directory"] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let (src, outside, aside) =
                (base.join("src"), base.join("outside"), base.join("aside"));
            for deep in ["deep1", "deep2"] {
                std::fs::create_dir_all(src.join(format!("a/{deep}/b/c"))).unwrap();
                write(&src.join(format!("a/{deep}/b/c/f.txt")), 3);
            }
            for index in 0..20 {
                write(&src.join(format!("a/x{index}.txt")), 4);
            }
            std::fs::create_dir_all(outside.join("deep1")).unwrap();
            std::fs::create_dir_all(outside.join("deep2")).unwrap();
            write(&outside.join("secret.txt"), 9);
            write(&outside.join("deep2/secret.txt"), 9);
            write(&outside.join("deep1/secret.txt"), 9);
            std::fs::create_dir_all(&aside).unwrap();
            // Whichever of `a`'s directories the walk enters first, it is in
            // its `b/c` with `a` let go and entries of `a` left.
            let once = std::sync::Once::new();
            let _seam = {
                let (src, outside, aside) = (src.clone(), outside.clone(), aside.clone());
                crate::held::before_entering_under(&src.clone(), move |entering| {
                    if !entering.ends_with("b/c") || exchange == "nothing" {
                        return;
                    }
                    once.call_once(|| {
                        std::fs::rename(src.join("a"), aside.join("a")).unwrap();
                        match exchange {
                            "a link" => symlink(&outside, src.join("a")).unwrap(),
                            _ => {
                                std::fs::create_dir_all(src.join("a/deep1")).unwrap();
                                std::fs::create_dir_all(src.join("a/deep2")).unwrap();
                                write(&src.join("a/secret.txt"), 9);
                                write(&src.join("a/deep2/secret.txt"), 9);
                                write(&src.join("a/deep1/secret.txt"), 9);
                                for index in 0..20 {
                                    write(&src.join(format!("a/x{index}.txt")), 9);
                                }
                            }
                        }
                    });
                })
            };
            let enumerator = FileEnumerator::new(FileFilter::default()).holding_at_most(2);
            let raced = walked(&enumerator, &src, false).unwrap();
            nothing_from_outside(&raced, exchange);
            if exchange == "nothing" {
                assert_eq!(raced.entries.len(), 1 + 20 + 2 * 4, "{exchange}");
                assert!(raced.errors.is_empty(), "{exchange}: {:?}", raced.errors);
            } else {
                assert_eq!(
                    raced
                        .errors
                        .iter()
                        .map(|error| (error.3.clone(), error.5))
                        .collect::<Vec<_>>(),
                    [(Some(PathBuf::from("a")), false)],
                    "{exchange}: the directory it could not read whole is said"
                );
            }
        }
    }

    /// The bound: a tree deeper than it is walked whole — as the walk by
    /// path walks it — and no more than the bound's directories are ever
    /// held beneath the root, beside the root itself (counted from
    /// `/proc/self/fd` at each entry given and before each directory is
    /// opened); none is held once the walk is done.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_tree_deeper_than_the_bound_is_walked_whole_holding_no_more() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("tree");
        let mut here = root.clone();
        for level in 0..40 {
            for sibling in ["a", "m", "z"] {
                std::fs::create_dir_all(here.join(format!("{sibling}{level}"))).unwrap();
                write(&here.join(format!("{sibling}{level}/f.txt")), level);
            }
            write(&here.join(format!("file{level}.txt")), level);
            here = here.join(format!("m{level}"));
        }
        let held_beneath = {
            let root = root.clone();
            move || {
                std::fs::read_dir("/proc/self/fd")
                    .unwrap()
                    .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
                    .filter(|target| target.starts_with(&root))
                    .count()
            }
        };
        for holds in [2, 4, WALK_HOLDS] {
            let enumerator = FileEnumerator::new(FileFilter::default()).holding_at_most(holds);
            let most = Arc::new(Mutex::new(0usize));
            let _counted = {
                let (most, held_beneath) = (Arc::clone(&most), held_beneath.clone());
                crate::held::before_entering_under(&root, move |_| {
                    let mut most = most.lock().unwrap();
                    *most = (*most).max(held_beneath());
                })
            };
            let mut given = Vec::new();
            enumerator
                .walk_held(
                    &root,
                    None,
                    |entry, _| {
                        let mut most = most.lock().unwrap();
                        *most = (*most).max(held_beneath());
                        given.push(entry.relative_path);
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
            let by_path = walked(&enumerator, &root, true).unwrap();
            assert_eq!(given, by_path.names(), "holding {holds}: walked whole");
            assert_eq!(given.len(), 40 * 7, "holding {holds}: every entry");
            let most = *most.lock().unwrap();
            assert!(
                most <= holds + 1,
                "holding {holds}: {most} descriptors beneath the root at once"
            );
            assert!(most >= holds.min(3), "holding {holds}: counted {most}");
            assert_eq!(
                held_beneath(),
                0,
                "holding {holds}: none held after the walk"
            );
        }
    }

    /// A source `tree` beside `outside` (a directory holding a file), with
    /// links of every sort: to a file, to a directory, nowhere, out by an
    /// absolute target and by a relative one, out and back in by `..`, from a
    /// directory below the root to a file at it, a target that is no text,
    /// and a name that is no text.
    fn links_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (root, outside) = (base.join("tree"), base.join("outside"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write(&root.join("a.txt"), 5);
        write(&outside.join("secret.txt"), 6);
        symlink("a.txt", root.join("to-file")).unwrap();
        symlink("sub", root.join("to-dir")).unwrap();
        symlink("nothing-here", root.join("dangling")).unwrap();
        symlink(&outside, root.join("out-absolute")).unwrap();
        symlink("../outside", root.join("out-relative")).unwrap();
        symlink("../tree/sub", root.join("out-and-in")).unwrap();
        symlink("../a.txt", root.join("sub/up")).unwrap();
        symlink(OsStr::from_bytes(b"t\xff\xfe"), root.join("raw-target")).unwrap();
        symlink("a.txt", root.join(OsStr::from_bytes(b"raw-\xffname"))).unwrap();
        (tmp, root, outside)
    }

    /// The links a walk gave, by name: what each holds and what it leads to.
    fn links_of(walked: &Walked) -> Vec<(PathBuf, String)> {
        walked
            .entries
            .iter()
            .filter(|entry| entry.2.starts_with("carried link"))
            .map(|entry| (entry.1.clone(), entry.2.clone()))
            .collect()
    }

    /// TREE_FIDELITY D1, D2 (slice 5): a walk that carries links gives each
    /// link below its root as the link it is — never followed, never
    /// entered — holding its target's BYTES as the system gave them, a name
    /// and a target that are no text among them; and says it leads to a
    /// directory, or to what is no directory, only where it resolves beneath
    /// the root: nowhere, out (absolutely or relatively), and out and back in,
    /// it is not known. Both walks give the same.
    #[test]
    fn a_walk_that_carries_links_gives_each_holding_its_target_bytes() {
        use crate::generated::LinkPointsTo as To;
        let (_tmp, root, _outside) = links_tree();
        let enumerator = FileEnumerator::new(FileFilter::default()).carrying_links(true);
        let held = walked(&enumerator, &root, false).unwrap();
        let by_path = walked(&enumerator, &root, true).unwrap();
        assert_eq!(held, by_path, "both walks give the same");
        let given = links_of(&held);
        let expect = |name: &[u8], target: &[u8], to: To| {
            (
                PathBuf::from(OsStr::from_bytes(name)),
                format!("carried link {:?} {to:?}", target.to_vec()),
            )
        };
        let mut wanted = vec![
            expect(b"to-file", b"a.txt", To::NotADirectory),
            expect(b"to-dir", b"sub", To::Directory),
            expect(b"dangling", b"nothing-here", To::NotKnown),
            expect(
                b"out-absolute",
                root.parent()
                    .unwrap()
                    .join("outside")
                    .as_os_str()
                    .as_bytes(),
                To::NotKnown,
            ),
            expect(b"out-relative", b"../outside", To::NotKnown),
            expect(b"out-and-in", b"../tree/sub", To::NotKnown),
            expect(b"sub/up", b"../a.txt", To::NotADirectory),
            expect(b"raw-target", b"t\xff\xfe", To::NotKnown),
            expect(b"raw-\xffname", b"a.txt", To::NotADirectory),
        ];
        let mut given_sorted = given.clone();
        given_sorted.sort();
        wanted.sort();
        if cfg!(not(target_os = "linux")) {
            // No walk beneath the root by the kernel: never known.
            for (_, said) in &mut wanted {
                *said = said
                    .replace("NotADirectory", "NotKnown")
                    .replace("Directory", "NotKnown");
            }
        }
        assert_eq!(given_sorted, wanted, "every link, as it holds");
        // Nothing beneath a link is walked: `to-dir/…` and `out-*/…` are not
        // given.
        for entry in &held.entries {
            let rel = entry.1.to_string_lossy().into_owned();
            let through = ["to-dir/", "out-absolute/", "out-relative/", "out-and-in/"]
                .iter()
                .any(|link| rel.starts_with(link));
            assert!(!through, "nothing through a link: {rel}");
        }
        assert!(held.passed_over.is_empty(), "none is not carried");

        // Taken or left by its name as a file is; sizes and ages take none.
        let mut excluding = FileFilter::default();
        excluding.exclude_files = vec!["to-*".into(), "*.txt".into()];
        let left = walked(
            &FileEnumerator::new(excluding).carrying_links(true),
            &root,
            false,
        )
        .unwrap();
        let names: Vec<PathBuf> = links_of(&left).into_iter().map(|link| link.0).collect();
        assert!(!names.contains(&PathBuf::from("to-file")), "{names:?}");
        assert!(names.contains(&PathBuf::from("dangling")), "{names:?}");
        let mut sized = FileFilter::default();
        sized.min_size = Some(1 << 20);
        sized.max_age = Some(std::time::Duration::from_secs(1));
        sized.reference_time = Some(SystemTime::now() + std::time::Duration::from_secs(86_400));
        let kept = walked(
            &FileEnumerator::new(sized).carrying_links(true),
            &root,
            false,
        )
        .unwrap();
        assert_eq!(links_of(&kept).len(), 9, "sizes and ages take no link");
        let mut including = FileFilter::default();
        including.include_files = vec!["dangl*".into()];
        let only = walked(
            &FileEnumerator::new(including).carrying_links(true),
            &root,
            false,
        )
        .unwrap();
        assert_eq!(
            links_of(&only)
                .into_iter()
                .map(|link| link.0)
                .collect::<Vec<_>>(),
            vec![PathBuf::from("dangling")],
            "an include takes a link by its name"
        );
        // A walk that does not carry links passes them over, as before.
        let not = walked(&FileEnumerator::new(FileFilter::default()), &root, false).unwrap();
        assert!(links_of(&not).is_empty());
        assert_eq!(not.passed_over.len(), 9, "{:?}", not.passed_over);
    }

    /// TREE_FIDELITY D2 (slice 5): what a link holds is read in the directory
    /// the walk holds — never by its path looked up again: that directory
    /// exchanged for a link to another tree, holding a link of the same name
    /// that holds another target, after the walk entered it and before the
    /// link is read, the link's entry holds what the source's link holds.
    #[test]
    fn a_links_directory_exchanged_before_it_is_read_does_not_lead_the_read_away() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (root, other, aside) = (base.join("tree"), base.join("other"), base.join("aside"));
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        symlink("inside", root.join("d/l")).unwrap();
        symlink("OUTSIDE", other.join("l")).unwrap();
        let (at, dir, to) = (root.join("d/l"), root.join("d"), other.clone());
        let once = std::sync::Once::new();
        BEFORE_A_LINK_IS_READ.lock().unwrap().push((
            at.clone(),
            Arc::new(move |_: &Path| {
                once.call_once(|| {
                    std::fs::rename(&dir, &aside).expect("move the directory aside");
                    symlink(&to, &dir).expect("a link in its place");
                });
            }),
        ));
        let given = walked(
            &FileEnumerator::new(FileFilter::default()).carrying_links(true),
            &root,
            false,
        );
        BEFORE_A_LINK_IS_READ
            .lock()
            .unwrap()
            .retain(|(hooked, _)| hooked != &at);
        let given = given.unwrap();
        let links = links_of(&given);
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(links[0].0, PathBuf::from("d/l"));
        assert!(
            links[0]
                .1
                .starts_with(&format!("carried link {:?}", b"inside".to_vec())),
            "the link read where the walk held its directory: {links:?}"
        );
    }

    /// TREE_FIDELITY D2 (slice 5), the race at the source the other way: a
    /// link the walk looked at, exchanged for a file before what it holds is
    /// read, is that entry's failure — said as an entry the walk could not
    /// read — never a link that holds nothing, and never the file now at its
    /// name. (A file exchanged for a link after its look fails at its read:
    /// `source::scan_opens_tests::a_file_exchanged_for_a_link_before_the_probe_fails_as_that_file`.)
    #[test]
    fn a_link_exchanged_for_a_file_before_it_is_read_is_its_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        symlink("somewhere", root.join("l")).unwrap();
        write(&root.join("a.txt"), 1);
        let at = root.join("l");
        let hooked = at.clone();
        let once = std::sync::Once::new();
        BEFORE_A_LINK_IS_READ.lock().unwrap().push((
            at.clone(),
            Arc::new(move |_: &Path| {
                once.call_once(|| {
                    std::fs::remove_file(&hooked).expect("the link goes");
                    std::fs::write(&hooked, b"SECRET").expect("a file in its place");
                });
            }),
        ));
        let given = walked(
            &FileEnumerator::new(FileFilter::default()).carrying_links(true),
            &root,
            false,
        );
        BEFORE_A_LINK_IS_READ
            .lock()
            .unwrap()
            .retain(|(hooked, _)| hooked != &at);
        let given = given.unwrap();
        assert!(
            given.entries.iter().all(|entry| entry.1 != Path::new("l")),
            "neither a link nor a file is given for it: {:?}",
            given.entries
        );
        assert!(
            given
                .errors
                .iter()
                .any(|error| error.3.as_deref() == Some(Path::new("l")) && error.5),
            "its failure, as an entry the walk could not read: {:?}",
            given.errors
        );
        assert_eq!(given.names(), [PathBuf::from("a.txt")]);
    }
}
