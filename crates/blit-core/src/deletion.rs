//! Shared contained filesystem deletion for mirror and explicit purge paths.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::disk_usage::Stopped;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeletionStats {
    pub files: u64,
    pub dirs: u64,
}

impl DeletionStats {
    pub fn total(self) -> u64 {
        self.files + self.dirs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryMode {
    /// Remove only empty directories. A filtered mirror may tolerate a
    /// non-empty directory because it can contain deliberately out-of-scope
    /// entries.
    EmptyOnly { tolerate_nonempty: bool },
    /// Remove each listed directory and its complete subtree. This is reserved
    /// for the explicit purge API, whose caller named that directory.
    Recursive,
}

#[derive(Debug)]
pub enum DeletionError {
    Cancelled {
        operation: &'static str,
    },
    Containment {
        operation: &'static str,
        target: PathBuf,
        source: eyre::Report,
    },
    Filesystem {
        operation: &'static str,
        action: &'static str,
        target: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for DeletionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { operation } => {
                write!(formatter, "{operation} aborted: cancellation requested")
            }
            Self::Containment {
                operation,
                target,
                source,
            } => write!(
                formatter,
                "{operation} containment {}: {source:#}",
                target.display()
            ),
            Self::Filesystem {
                operation,
                action,
                target,
                source,
            } => write!(
                formatter,
                "{operation} {action} {}: {source}",
                target.display()
            ),
        }
    }
}

impl std::error::Error for DeletionError {}

pub struct DeletionOptions<'a> {
    pub operation: &'static str,
    pub canonical_root: Option<&'a Path>,
    pub abort: Option<&'a AtomicBool>,
    pub execute: bool,
    pub directory_mode: DirectoryMode,
}

/// Resolve and classify explicit purge targets without following symlinks.
/// Containment is verified before even reading target metadata, then verified
/// again by [`execute_deletion_plan`] immediately before mutation.
pub fn classify_explicit_targets(
    module_root: &Path,
    canonical_root: &Path,
    rel_paths: impl IntoIterator<Item = PathBuf>,
    operation: &'static str,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), DeletionError> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for rel in rel_paths {
        if rel.as_os_str().is_empty() || rel == Path::new(".") {
            continue;
        }
        let target = module_root.join(rel);
        crate::path_safety::verify_contained(canonical_root, &target).map_err(|source| {
            DeletionError::Containment {
                operation,
                target: target.clone(),
                source,
            }
        })?;
        let metadata = match std::fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(DeletionError::Filesystem {
                    operation,
                    action: "stat",
                    target,
                    source,
                });
            }
        };
        if metadata.file_type().is_dir() {
            dirs.push(target);
        } else {
            files.push(target);
        }
    }
    Ok((files, dirs))
}

/// Execute one already-ordered deletion plan.
///
/// Files are processed before directories. Callers that use `EmptyOnly` must
/// provide directories deepest-first; recursive purge callers do not depend on
/// directory ordering. Every target is checked against `canonical_root` before
/// it is counted or touched. Missing entries are tolerated for idempotence.
pub fn execute_deletion_plan(
    files: &[PathBuf],
    dirs: &[PathBuf],
    options: DeletionOptions<'_>,
) -> Result<DeletionStats, DeletionError> {
    execute_deletion_plan_reporting(files, dirs, options, &mut |_, _| {})
}

/// [`execute_deletion_plan`], calling `removed(target, is_dir)` for each
/// entry it actually removed — not for one already missing, and not on a
/// dry run (`execute: false`) — so a job log can name every deletion
/// (JOB_LOGS jl-1b).
pub fn execute_deletion_plan_reporting(
    files: &[PathBuf],
    dirs: &[PathBuf],
    options: DeletionOptions<'_>,
    removed: &mut dyn FnMut(&Path, bool),
) -> Result<DeletionStats, DeletionError> {
    let prepare = |target: &Path| -> Result<(), DeletionError> {
        if options
            .abort
            .is_some_and(|abort| abort.load(Ordering::Acquire))
        {
            return Err(DeletionError::Cancelled {
                operation: options.operation,
            });
        }
        if let Some(root) = options.canonical_root {
            crate::path_safety::verify_contained(root, target).map_err(|source| {
                DeletionError::Containment {
                    operation: options.operation,
                    target: target.to_path_buf(),
                    source,
                }
            })?;
        }
        Ok(())
    };
    let filesystem_error =
        |action: &'static str, target: &Path, source: std::io::Error| DeletionError::Filesystem {
            operation: options.operation,
            action,
            target: target.to_path_buf(),
            source,
        };

    let mut stats = DeletionStats::default();
    for file in files {
        prepare(file)?;
        if !options.execute {
            stats.files += 1;
            continue;
        }
        #[cfg(windows)]
        crate::win_fs::clear_readonly_recursive(file);
        match std::fs::remove_file(file) {
            Ok(()) => {
                stats.files += 1;
                removed(file, false);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::IsADirectory
                    && options.directory_mode == DirectoryMode::Recursive =>
            {
                #[cfg(windows)]
                crate::win_fs::clear_readonly_recursive(file);
                match std::fs::remove_dir_all(file) {
                    Ok(()) => {
                        stats.dirs += 1;
                        removed(file, true);
                    }
                    Err(inner) if inner.kind() == std::io::ErrorKind::NotFound => {}
                    Err(inner) => {
                        return Err(filesystem_error("remove directory tree", file, inner))
                    }
                }
            }
            Err(error) => return Err(filesystem_error("remove file", file, error)),
        }
    }

    for dir in dirs {
        prepare(dir)?;
        if !options.execute {
            stats.dirs += 1;
            continue;
        }
        #[cfg(windows)]
        crate::win_fs::clear_readonly_recursive(dir);
        let result = match options.directory_mode {
            DirectoryMode::EmptyOnly { .. } => std::fs::remove_dir(dir),
            DirectoryMode::Recursive => std::fs::remove_dir_all(dir),
        };
        match result {
            Ok(()) => {
                stats.dirs += 1;
                removed(dir, true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error)
                if matches!(
                    options.directory_mode,
                    DirectoryMode::EmptyOnly {
                        tolerate_nonempty: true
                    }
                ) && (error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    || error.raw_os_error() == Some(66)) => {}
            Err(error) => {
                let action = match options.directory_mode {
                    DirectoryMode::EmptyOnly { .. } => "remove directory",
                    DirectoryMode::Recursive => "remove directory tree",
                };
                return Err(filesystem_error(action, dir, error));
            }
        }
    }

    Ok(stats)
}

/// [`execute_deletion_plan_reporting`] for a plan of entries below
/// `named_root` — the destination as the run names it — that removes each
/// one relative to the directory that holds it (TREE_FIDELITY D10, slice 2).
///
/// On Unix, with a canonical root and directories removed only when empty
/// (`mirror`'s plan): the named root is checked, once, to lie in the
/// canonical root, and each entry is then removed by its name IN its
/// directory, that directory reached from the canonical root — opened from
/// `/` one name at a time and held — one name at a time, never through a
/// link ([`Remover`]): a link is removed as the link it is, and nothing is
/// deleted through one. A directory on the way exchanged for a link after
/// the plan was made is an error for that entry, not a way out; by its
/// path, a check of the whole path and then a removal by the same path
/// deleted whatever a link put there between the two led to. Elsewhere,
/// and for any other plan, as [`execute_deletion_plan_reporting`].
pub fn execute_deletion_plan_beneath(
    files: &[PathBuf],
    dirs: &[PathBuf],
    named_root: &Path,
    options: DeletionOptions<'_>,
    removed: &mut dyn FnMut(&Path, bool),
) -> Result<DeletionStats, DeletionError> {
    execute_deletion_plan_held(files, dirs, named_root, None, options, removed)
}

/// [`execute_deletion_plan_beneath`], starting from the root the run HOLDS
/// where it holds one (TREE_FIDELITY D10, slice 2): `held`, the
/// destination's root as its writers hold it ([`crate::copy::Within`]) —
/// held where it was judged, by a daemon's resolver beneath its module or
/// by the run as it began. Each entry is then removed by its name in its
/// directory, reached a name at a time from THAT directory, never from the
/// root's path looked up again (the plan itself is the caller's to have
/// made of that root: [`the_root_is_the_one_held`]). Reached again by its
/// canonical path as the pass began, a root whose path had been given to
/// another directory had that directory's entries deleted — and one given
/// a link out, those of wherever the link led. Where nothing is held —
/// `held` `None`, a destination that is one file, and off Unix — as
/// [`execute_deletion_plan_beneath`] has it.
pub(crate) fn execute_deletion_plan_held(
    files: &[PathBuf],
    dirs: &[PathBuf],
    named_root: &Path,
    held: Option<&crate::copy::Within>,
    options: DeletionOptions<'_>,
    removed: &mut dyn FnMut(&Path, bool),
) -> Result<DeletionStats, DeletionError> {
    #[cfg(unix)]
    if let DirectoryMode::EmptyOnly { tolerate_nonempty } = options.directory_mode {
        if let Some(beneath) = held.and_then(|within| HeldRoot::of(within, named_root)) {
            return remove_beneath(
                files,
                dirs,
                named_root,
                Some(beneath),
                tolerate_nonempty,
                &options,
                removed,
            );
        }
        if options.canonical_root.is_some() {
            return remove_beneath(
                files,
                dirs,
                named_root,
                None,
                tolerate_nonempty,
                &options,
                removed,
            );
        }
    }
    let _ = (named_root, held);
    execute_deletion_plan_reporting(files, dirs, options, removed)
}

/// TREE_FIDELITY D10 (slice 2): where a pass's root is, as the run holds it:
/// the directory held, its canonical path, and where the root the plan
/// names lies beneath it (nothing, when it is that directory).
#[cfg(unix)]
struct HeldRoot<'a> {
    directory: &'a std::os::unix::io::OwnedFd,
    canonical: &'a Path,
    place: PathBuf,
}

#[cfg(unix)]
impl<'a> HeldRoot<'a> {
    /// `named_root` as `within` holds it, or `None` where it holds no
    /// directory or the path lies beneath neither of its names.
    fn of(within: &'a crate::copy::Within, named_root: &Path) -> Option<Self> {
        Some(Self {
            directory: within.held_directory()?,
            canonical: within.path(),
            place: within.place(named_root)?,
        })
    }
}

/// TREE_FIDELITY D10 (slice 2): whether `named_root`'s path still leads to
/// the directory `within` holds at its place — the directory reached from
/// the one held, a name at a time and never through a link, is the one the
/// path names now (device and file number; nothing at either is the same
/// nothing). Asked as a `mirror` pass begins, before its plan is made by
/// that path: not so, the refusal of the pass — what the path names is not
/// the destination this run holds, and a plan made of it is not one to
/// apply there. `Ok` where nothing is held to be asked.
pub(crate) fn the_root_is_the_one_held(
    named_root: &Path,
    within: Option<&crate::copy::Within>,
    operation: &'static str,
) -> Result<(), DeletionError> {
    #[cfg(unix)]
    if let Some(held) = within.and_then(|within| HeldRoot::of(within, named_root)) {
        return held
            .leads_here(named_root)
            .map_err(|source| DeletionError::Containment {
                operation,
                target: named_root.to_path_buf(),
                source,
            });
    }
    let _ = (named_root, within, operation);
    Ok(())
}

/// TREE_FIDELITY D10 (slice 2): the root a `mirror` pass's plan is walked
/// beneath — the directory `within` holds, at `named_root`'s place in it:
/// the very directory the pass's removals start from
/// ([`execute_deletion_plan_held`]), so that the plan and the removals are of
/// one directory, whatever `named_root`'s path names at any moment of the
/// pass. `None` where nothing is held — `within` `None`, a destination that
/// is one file, a path beneath neither of its names, and off Unix: the plan
/// is then walked from the path, as it always was. `NotFound` where the
/// place is not there.
pub(crate) fn the_root_held_to_plan(
    named_root: &Path,
    within: Option<&crate::copy::Within>,
) -> Option<std::io::Result<crate::rooted::SourceRoot>> {
    #[cfg(unix)]
    if let Some(held) = within.and_then(|within| HeldRoot::of(within, named_root)) {
        return Some(crate::rooted::SourceRoot::held_beneath(
            named_root,
            held.directory,
            &held.place,
        ));
    }
    let _ = (named_root, within);
    None
}

#[cfg(unix)]
impl HeldRoot<'_> {
    /// `Ok` when `named_root`'s path leads now to the root reached from the
    /// directory held; the refusal when it leads elsewhere.
    fn leads_here(&self, named_root: &Path) -> Result<(), eyre::Report> {
        use std::os::unix::fs::MetadataExt as _;
        let not_there = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
        let reached_is = match anchored::identity_beneath(self.directory, &self.place) {
            Ok(identity) => Some(identity),
            Err(error) if not_there(&error) => None,
            Err(error) => return Err(eyre::Report::new(error)),
        };
        let named_is = match std::fs::metadata(named_root) {
            Ok(found) => Some((found.dev(), found.ino())),
            Err(error) if not_there(&error) => None,
            Err(error) => return Err(eyre::Report::new(error)),
        };
        if reached_is != named_is {
            return Err(eyre::eyre!(
                "{} is no longer the directory this run holds: something else has been put at \
                 its path",
                named_root.display()
            ));
        }
        Ok(())
    }
}

/// [`execute_deletion_plan_held`]'s removal by held parent (Unix): from the
/// root the run holds (`held`), or — where it holds none — from the
/// canonical root, opened from `/` a name at a time as the pass begins.
#[cfg(unix)]
fn remove_beneath(
    files: &[PathBuf],
    dirs: &[PathBuf],
    named_root: &Path,
    held: Option<HeldRoot<'_>>,
    tolerate_nonempty: bool,
    options: &DeletionOptions<'_>,
    removed: &mut dyn FnMut(&Path, bool),
) -> Result<DeletionStats, DeletionError> {
    let operation = options.operation;
    let containment = |target: &Path, source: eyre::Report| DeletionError::Containment {
        operation,
        target: target.to_path_buf(),
        source,
    };
    let (named, mut remover) = match held {
        // TREE_FIDELITY D10: from the root as the run holds it — nothing is
        // looked up by its path.
        Some(held) => {
            let root = held
                .directory
                .try_clone()
                .map_err(|source| DeletionError::Filesystem {
                    operation,
                    action: "hold the root",
                    target: named_root.to_path_buf(),
                    source,
                })?;
            (
                held.canonical.join(&held.place),
                Remover::held(held.canonical, anchored::Passage::held(root)),
            )
        }
        None => {
            let canonical = options
                .canonical_root
                .expect("a pass by path has a canonical root");
            // R46-F3's check, once for the pass: the root the plan names
            // lies in the canonical root. Below it nothing is looked up by
            // its path again.
            crate::path_safety::verify_contained(canonical, named_root)
                .map_err(|source| containment(named_root, source))?;
            let named = crate::path_safety::canonical_target_path(named_root)
                .map_err(|source| containment(named_root, source))?;
            (named, Remover::below(canonical))
        }
    };
    let filesystem_error =
        |action: &'static str, target: &Path, source: std::io::Error| DeletionError::Filesystem {
            operation,
            action,
            target: target.to_path_buf(),
            source,
        };
    let beneath = |target: &Path| -> Result<PathBuf, DeletionError> {
        if options
            .abort
            .is_some_and(|abort| abort.load(Ordering::Acquire))
        {
            return Err(DeletionError::Cancelled { operation });
        }
        match target.strip_prefix(named_root) {
            Ok(below) if !below.as_os_str().is_empty() => Ok(named.join(below)),
            _ => Err(containment(
                target,
                eyre::eyre!("it lies beneath no part of the destination"),
            )),
        }
    };

    let mut stats = DeletionStats::default();
    for file in files {
        let at = beneath(file)?;
        if !options.execute {
            stats.files += 1;
            continue;
        }
        between("removing a planned entry", file);
        match remover.remove(&at, false) {
            Ok(()) => {
                stats.files += 1;
                removed(file, false);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(filesystem_error("remove file", file, error)),
        }
    }
    for dir in dirs {
        let at = beneath(dir)?;
        if !options.execute {
            stats.dirs += 1;
            continue;
        }
        between("removing a planned entry", dir);
        match remover.remove(&at, true) {
            Ok(()) => {
                stats.dirs += 1;
                removed(dir, true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error)
                if tolerate_nonempty
                    && (error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                        || error.raw_os_error() == Some(libc::ENOTEMPTY)) => {}
            Err(error) => return Err(filesystem_error("remove directory", dir, error)),
        }
    }
    Ok(stats)
}

/// One entry [`remove_as_rm`] could not remove, and why.
#[derive(Debug)]
pub struct RemovalFailure {
    /// The entry, below the operand; empty for the operand itself.
    pub relative_path: PathBuf,
    pub error: std::io::Error,
}

/// What became of one operand of a removal, held whole
/// ([`remove_as_rm`]).
#[derive(Debug, Default)]
pub struct Removal {
    /// Entries removed: the operand and everything below it.
    pub removed: u64,
    /// EVERY entry that could not be removed, in the order met. Empty
    /// when the operand is gone (or, with `force`, was never there).
    pub failures: Vec<RemovalFailure>,
}

/// What an entry that is no directory is, as a removal for a move is told
/// of it before it removes it (cr-uv3-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Met {
    pub kind: MetKind,
    /// The entry as it stands, whole (cr-uv4-1): what a move's account
    /// must have held for it to go.
    pub version: crate::moved::Version,
    /// How many names the file has (cr-uv5-3); 1 where the system does
    /// not say.
    pub links: u64,
    /// cr-uv7-1: what the entry holds, where its version cannot answer
    /// for it.
    pub content: Content,
}

/// cr-uv7-1: what a removal read of an entry's content, when it had to —
/// for a later name of a file with several, whose version after the
/// removal's own unlink cannot tell it from the file rewritten in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Content {
    /// Not asked: the entry's version answers for it.
    #[default]
    NotAsked,
    /// Its content's digest ([`crate::moved::content_of`]).
    Digest([u8; 32]),
    /// It had to be read and could not be — as the file that was looked
    /// at (cr-uv8-1): another file, or changed — so nothing answers for it.
    Unreadable,
}

/// What kind of entry [`Met`] is: the entry itself, a link being a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetKind {
    File,
    Link,
    Directory,
    Other,
}

/// Asked of each entry before it is removed, with its path below the
/// operand (empty for the operand itself): `Some` is why it STAYS — it is
/// left where it is and reported with that reason, and the directories
/// above it stay with it — and `None` lets it go (cr-uv3-1). An entry
/// that is no directory is asked about before it goes; a directory
/// (local-move-loses-uncarried) once what was removed below it has left
/// it empty, just before it is removed by itself — never with anything
/// in it — and only if nothing below it stayed. cr-r50-2: the operand
/// itself, a directory, is asked about first too, as it was opened and
/// before anything in it is visited (Unix): any reason but that the move
/// did not carry it ([`crate::moved::Stays::NotCarried`]) leaves it, and
/// everything in it, untouched.
pub type Keep<'a> = &'a dyn Fn(&Path, &Met) -> Option<std::io::Error>;

/// How [`remove_as_rm`] treats one operand: `rm`'s own two options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RmOptions {
    /// `-r`: a directory is removed with everything in it. Without it a
    /// directory is refused — "Is a directory" — and nothing is touched.
    pub recursive: bool,
    /// `-f`: an operand that is not there is no failure.
    pub force: bool,
}

/// Entries removed ONE AT A TIME, each by its name in the directory that
/// holds it (`find -delete`, slice 4): an empty directory, or anything
/// else — a link as the link it is. Nothing below a directory is ever
/// removed with it; one that still holds something stays, and says so.
///
/// On Unix the directory is reached from the root one name at a time,
/// never through a link, and kept while entries of it are removed — a
/// walk gives a directory's entries together. A directory swapped for a
/// link after the walk listed it is an error for what was in it, not a
/// way out of the root. Elsewhere an entry is removed by its path, which
/// must lie in the root.
pub struct Remover {
    canonical_root: PathBuf,
    /// cr-r47-1: the root itself, opened from `/` one name at a time and
    /// never through a link the first time it is needed, and held: every
    /// directory an entry is removed from is reached from it.
    #[cfg(unix)]
    root: Option<anchored::Passage>,
    #[cfg(unix)]
    held: Option<(PathBuf, anchored::Passage, Option<(u64, u64)>)>,
}

impl Remover {
    /// A remover for entries below `canonical_root` — a path with no link
    /// in it.
    pub fn below(canonical_root: &Path) -> Self {
        Self {
            canonical_root: canonical_root.to_path_buf(),
            #[cfg(unix)]
            root: None,
            #[cfg(unix)]
            held: None,
        }
    }

    /// TREE_FIDELITY D10 (slice 2): a remover for entries below
    /// `canonical_root` that starts from `root`, that directory as a run
    /// holds it — never opened by its path.
    #[cfg(unix)]
    fn held(canonical_root: &Path, root: anchored::Passage) -> Self {
        Self {
            canonical_root: canonical_root.to_path_buf(),
            root: Some(root),
            held: None,
        }
    }

    /// Remove the entry at `target`: an empty directory when `directory`,
    /// anything else otherwise. `target`'s directory is a path with no
    /// link in it, at or below the root; the root itself is never removed.
    pub fn remove(&mut self, target: &Path, directory: bool) -> std::io::Result<()> {
        self.remove_found(target, directory, None)
    }

    /// [`Self::remove`] of an entry a walk found (cr-uv10-2): `seen` —
    /// the directory it was found in, and which file it was, device and
    /// number each — must be what this removal holds and finds there, or
    /// it stays. A directory replaced after the walk read it, holding an
    /// entry of the same name — another file, or another name for the same
    /// one — gave that entry up in the found one's place. Unix only;
    /// elsewhere `seen` is not asked.
    pub fn remove_found(
        &mut self,
        target: &Path,
        directory: bool,
        seen: Option<((u64, u64), Option<(u64, u64)>, Option<MetKind>)>,
    ) -> std::io::Result<()> {
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            return Err(leaves_the_root());
        };
        if !parent.starts_with(&self.canonical_root) {
            return Err(leaves_the_root());
        }
        #[cfg(unix)]
        {
            use anchored::ByName as _;
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::CString::new(name.as_bytes())?;
            if self.held.as_ref().is_none_or(|(held, _, _)| held != parent) {
                self.held = None;
                let root = match &mut self.root {
                    Some(root) => root,
                    root => root.insert(anchored::Passage::open_root(&self.canonical_root)?),
                };
                let below = parent
                    .strip_prefix(&self.canonical_root)
                    .map_err(|_| leaves_the_root())?;
                between("opening the operand's directory", parent);
                let passage = root.below(below)?;
                // Which directory it is, once for all its entries.
                let identity = passage.version().ok().map(|held| (held.device, held.inode));
                self.held = Some((parent.to_path_buf(), passage, identity));
            }
            let (_, passage, identity) = self.held.as_ref().expect("held just above");
            if let Some((within, entry, kind)) = seen {
                if *identity != Some(within) {
                    return Err(std::io::Error::other(
                        "the directory it was found in is not the one there now",
                    ));
                }
                // cr-uv11-1: and, where the walk said, the kind it was.
                if entry.is_some() || kind.is_some() {
                    let met = passage.met(&name)?;
                    let replaced = entry
                        .is_some_and(|entry| (met.version.device, met.version.inode) != entry)
                        || kind.is_some_and(|kind| met.kind != kind);
                    if replaced {
                        return Err(std::io::Error::other(
                            "it is not what was found: it was replaced since",
                        ));
                    }
                }
            }
            passage.remove(&name, directory)
        }
        #[cfg(not(unix))]
        {
            let _ = (name, seen);
            crate::path_safety::verify_contained(&self.canonical_root, target)
                .map_err(|_| leaves_the_root())?;
            if directory {
                // By itself: a directory that is not empty stays, and
                // nothing in it is touched — its entries' read-only
                // attributes included (AC-12).
                std::fs::remove_dir(target)
            } else {
                remove_what_is_no_directory(target)
            }
        }
    }
}

/// Elsewhere than Unix: remove a file or a link by its path. A file's
/// read-only attribute is cleared first — its own, and nothing else's. A
/// link to a directory, which Windows removes the way it removes a
/// directory, goes as the link, and what it points to stays. A directory
/// standing where the walk met something else stays, untouched.
///
/// NOT RUN where this was written (Linux): it compiles for Windows, and
/// no more is known of it.
#[cfg(not(unix))]
#[allow(clippy::permissions_set_readonly_false)]
fn remove_what_is_no_directory(target: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(target)?;
    if metadata.file_type().is_symlink() {
        return std::fs::remove_file(target).or_else(|_| std::fs::remove_dir(target));
    }
    if metadata.is_dir() {
        return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory));
    }
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(target, permissions);
    }
    std::fs::remove_file(target)
}

/// What a removal says as it goes: the count of what went, and each entry
/// that did not, handed on at once (cr-uv1-5). Nothing is held back and
/// nothing left out — a tree with a million entries that cannot be
/// removed reports a million, as `rm` does, and holds none of them here.
struct Report<'a> {
    removed: u64,
    failed: &'a mut dyn FnMut(RemovalFailure) -> Result<(), Stopped>,
    /// Whoever was being told has gone: the removal stops.
    unheard: bool,
}

impl Report<'_> {
    /// One entry that could not be removed.
    fn fail(&mut self, relative_path: PathBuf, error: std::io::Error) {
        if !self.unheard
            && (self.failed)(RemovalFailure {
                relative_path,
                error,
            })
            .is_err()
        {
            self.unheard = true;
        }
    }
}

/// Remove one operand the way `rm` does (UTILITY_VERBS_LOCAL_PARITY
/// slice 2, AC-3 and AC-12):
///
/// - an operand that is not there fails with the system's own error
///   (`No such file or directory`), unless `force`;
/// - a directory fails with `Is a directory` unless `recursive`, and
///   nothing in it is touched;
/// - a symbolic link named as the operand, or met below it, is removed as
///   the link it is and never followed; one on the way to the operand, or
///   named with a separator after it, is followed, as `rm` follows it,
///   within the root (below);
/// - a tree is removed contents first, and an entry that cannot be removed
///   is REPORTED and passed over — the walk goes on, and every directory
///   above the failure is left standing without a second report, as
///   `rm -r` leaves it. ([`execute_deletion_plan`] stops at the first
///   failure; a mirror's delete pass wants that, a user's `rm` does not.)
///
/// `as_directory` is how the operand was TYPED (cr-uv1-1): with a
/// separator after it. `rm` then removes it only if it is a directory —
/// `rm doc/` of a file is `Not a directory`, which `-f` passes over as it
/// does a missing operand, the file left where it is. A link typed so is
/// FOLLOWED, as `rm` follows it (D-2026-11-27-5, measured with GNU
/// coreutils 9.12): to a directory, it is `Is a directory` without `-r`;
/// with `-r` what is in that directory is removed and then the name typed
/// is not, the system's own `Not a directory` for it — which `-f` passes
/// over — unless something in it stayed, when that alone is told, as `rm`
/// tells it. A link typed so to anything else, to nothing, or round in a
/// ring is `Not a directory`. A link typed so to the ROOT itself — `.` at
/// the top, `..` below it, its absolute path, a chain — is the root, and
/// is refused as the root is ([`THE_ROOT_ITSELF`], [`is_the_root_itself`]),
/// whatever the options, with nothing touched (AC-3). On Unix; elsewhere a
/// link typed so is not gone through, and nothing is removed.
///
/// `target` must lie in `canonical_root`, and that is found out before
/// anything is removed. One that does not — or whose place cannot be found
/// out, below a directory that cannot be searched — is a FAILURE OF THAT
/// OPERAND, like any other (cr-uv1-3): `rm a blocked/b c` removes `a` and
/// `c` and says why `blocked/b` stays. `Err` is for what is not about one
/// operand: a cancelled operation.
///
/// # Links on the way (D-2026-11-27-5)
///
/// A link on the way to the operand is followed, as `rm` follows it —
/// beneath the root, and never out of it (`anchored::reach`): one that
/// leads out, by its own text or by any link after it, is the operand's
/// failure, `the path leaves the module` ([`leads_out_of_the_root`]), `-f`
/// or not, and nothing is removed; nothing outside the root is even looked
/// at. With no root, the root is `/`.
///
/// # Anchoring (cr-uv1-2)
///
/// A check made on a path says nothing about what that path names a
/// moment later: a directory inside the root can be swapped for a link
/// that leaves it. So on Unix nothing here is found by a path twice. The
/// operand's directory is reached from the root one name at a time, each
/// looked up IN the directory before it, a link read where it stands and
/// followed by the same rule; every directory of the tree is opened IN the
/// one that listed it, never through a link; and a directory is listed,
/// and emptied, through the one descriptor it was opened with
/// (`anchored::Dir`). The directories on the way to the operand are opened
/// to be searched and no more (`anchored::Passage`, cr-uv2-4): `rm` asks
/// nothing else of them. What cannot be opened so — one that cannot be
/// read — is one reported failure, and nothing is removed by its path
/// instead. A link put on the way while this runs is followed by the rule
/// every link is, and so leads nowhere out either.
///
/// Elsewhere the standard library's own recursive removal does the tree:
/// it is anchored to handles in the same way, but it stops at the first
/// entry it cannot remove, so a tree with one such entry is left with
/// whatever had not gone yet and one failure, reported for the operand.
pub fn remove_as_rm(
    target: &Path,
    as_directory: bool,
    canonical_root: Option<&Path>,
    options: RmOptions,
    abort: Option<&AtomicBool>,
) -> Result<Removal, DeletionError> {
    let mut failures = Vec::new();
    let called_off = || abort.is_some_and(|abort| abort.load(Ordering::Acquire));
    let removed = remove_as_rm_reporting(
        target,
        as_directory,
        canonical_root,
        options,
        Some(&called_off),
        &mut |failure| {
            failures.push(failure);
            Ok(())
        },
    )?;
    Ok(Removal { removed, failures })
}

/// [`remove_as_rm`], telling `failed` of each entry that could not be
/// removed AS IT IS MET (cr-uv1-5) and returning the count of what went.
/// Every failure is told; none is counted in place of being named.
/// `failed` answering `Err(Stopped)` — whoever was listening has gone —
/// ends the removal where it is, as a cancelled one.
///
/// `called_off` is asked before the operand is touched and before each
/// entry below it (cr-uv2-3), and a `true` ends the removal there. A
/// removal that fails nowhere tells `failed` nothing, so a listener that
/// had gone was found out only at the end, with everything removed for
/// nobody.
pub fn remove_as_rm_reporting(
    target: &Path,
    as_directory: bool,
    canonical_root: Option<&Path>,
    options: RmOptions,
    called_off: Option<&dyn Fn() -> bool>,
    failed: &mut dyn FnMut(RemovalFailure) -> Result<(), Stopped>,
) -> Result<u64, DeletionError> {
    remove_what_may_go(
        target,
        as_directory,
        canonical_root,
        options,
        called_off,
        None,
        failed,
    )
}

/// [`remove_as_rm_reporting`], asking `keep` of each entry that is no
/// directory before it goes (cr-uv3-1), and of each directory once it is
/// empty, before it is removed by itself (local-move-loses-uncarried; see
/// [`Keep`]). What `keep` holds back is told to `failed` like any entry
/// that could not be removed, and the directories above it stay with it.
pub fn remove_what_may_go(
    target: &Path,
    as_directory: bool,
    canonical_root: Option<&Path>,
    options: RmOptions,
    called_off: Option<&dyn Fn() -> bool>,
    keep: Option<Keep<'_>>,
    failed: &mut dyn FnMut(RemovalFailure) -> Result<(), Stopped>,
) -> Result<u64, DeletionError> {
    let mut report = Report {
        removed: 0,
        failed,
        unheard: false,
    };
    remove_operand(
        target,
        as_directory,
        canonical_root,
        options,
        called_off,
        keep,
        false,
        &mut report,
    )?;
    if report.unheard {
        return Err(DeletionError::Cancelled {
            operation: RM_OPERATION,
        });
    }
    Ok(report.removed)
}

/// cr-r46-7: why the directory an [`empty_what_may_go`] empties and
/// leaves must not be emptied at all: `keep`'s reason for it, unless that
/// reason is only that the move did not carry it
/// ([`crate::moved::Stays::NotCarried`]) — it is left anyway. Told by the reason's kind, never its words.
fn stays_other_than_left(keep: Keep<'_>, met: &Met) -> Option<std::io::Error> {
    keep(Path::new(""), met)
        .filter(|error| crate::moved::Stays::of(error) != Some(crate::moved::Stays::NotCarried))
}

/// cr-r50-2: why a move's removal (`keep`) must not empty `dir` — the
/// source's own directory, as it was OPENED — at all: it is not the
/// directory the move read there ([`stays_other_than_left`]; a hand-made
/// account that says nothing of what was read there shows nothing either).
/// Asked before anything in it is visited, of the directory that is held,
/// never of a name that may lead elsewhere by now.
#[cfg(unix)]
fn opened_stays(keep: Keep<'_>, dir: &anchored::Dir) -> Option<std::io::Error> {
    match dir.version() {
        Ok(version) => stays_other_than_left(
            keep,
            &Met {
                kind: MetKind::Directory,
                version,
                links: 1,
                content: Content::NotAsked,
            },
        ),
        Err(error) => Some(error),
    }
}

/// cr-r46-6: [`remove_what_may_go`] of what is IN the directory `target`,
/// the directory itself left where it is — a move's removal of a source
/// that is no entry it can take by its own name: `.`, the current
/// directory, on this machine, and a module's root on a daemon. Every
/// entry below it is asked about as `keep` answers, as below any operand;
/// `target` itself is not, and stays. A `target` that is not there is
/// nothing to remove; one that is no directory is that failure.
///
/// cr-r50-2: `target` is looked at by its own name in the directory that
/// holds it, a link standing there never followed — a link, dangling or
/// not, is what stands there, asked about as `keep` answers — and the
/// directory opened is shown by `keep` to be the one the move read before
/// anything in it is visited.
///
/// A move of `.` copied what was in it and then refused `.`; a move of a
/// module's root copied the module and then refused its root.
pub fn empty_what_may_go(
    target: &Path,
    canonical_root: Option<&Path>,
    called_off: Option<&dyn Fn() -> bool>,
    keep: Keep<'_>,
    failed: &mut dyn FnMut(RemovalFailure) -> Result<(), Stopped>,
) -> Result<u64, DeletionError> {
    let mut report = Report {
        removed: 0,
        failed,
        unheard: false,
    };
    remove_operand(
        target,
        true,
        canonical_root,
        RmOptions {
            recursive: true,
            force: true,
        },
        called_off,
        Some(keep),
        true,
        &mut report,
    )?;
    if report.unheard {
        return Err(DeletionError::Cancelled {
            operation: RM_OPERATION,
        });
    }
    Ok(report.removed)
}

/// The system's words for a name typed as a directory that is none.
fn not_a_directory() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotADirectory, "Not a directory")
}

const RM_OPERATION: &str = "rm";

/// Why an operand that leaves the root is not removed: the refusal of a
/// path that leads out of the root it is removed in — a type of its own
/// (D-2026-11-24-1, [`crate::path_safety::LeadsOutOfTheRoot`]), so that it
/// is told from any other `Permission denied` by what it is, never by its
/// words.
fn leaves_the_root() -> std::io::Error {
    crate::path_safety::LeadsOutOfTheRoot::error(
        std::io::ErrorKind::PermissionDenied,
        "the path leaves the module",
    )
}

/// Whether `error` is the refusal of a path that leads out of the root
/// ([`directory_beneath`], [`remove_as_rm`], [`Remover`]) — the one refusal
/// every walk by descriptor gives a way out
/// ([`crate::path_safety::leads_out_of_the_root`]).
pub fn leads_out_of_the_root(error: &std::io::Error) -> bool {
    crate::path_safety::leads_out_of_the_root(error)
}

/// D-2026-11-27-5: the directory `below` names in `canonical_root` — a
/// path with no link in it — every link on the way followed as the system
/// follows it for `rm` and `find`, beneath the root and never out of it,
/// by descriptors (`anchored::reach`): as a path with no link in it, for
/// a [`Remover`] to be given. A link that leads out of the root is
/// [`leads_out_of_the_root`]; anything else is the system's error for the
/// name that met it. Unix.
#[cfg(unix)]
pub fn directory_beneath(canonical_root: &Path, below: &Path) -> std::io::Result<PathBuf> {
    anchored::reach(canonical_root, below).map(|reached| canonical_root.join(reached.names()))
}

/// cr-r47-3: where a start of `find -delete` stands below a root, found
/// by [`start_beneath`]: the directory that holds its own entry, which
/// directory that is and which entry its last name names there, and —
/// typed with a separator after it — where it leads.
#[cfg(unix)]
#[derive(Debug)]
pub struct StartBeneath {
    /// The directory that holds the start's entry: a path with no link in
    /// it.
    pub directory: PathBuf,
    /// Which directory that is: its device, and its number there.
    pub directory_identity: (u64, u64),
    /// The entry the start's last name names in it — itself, a link being
    /// a link: which file it is, and its kind. `None` when nothing can be
    /// looked at by that name.
    pub entry: Option<((u64, u64), MetKind)>,
    /// Typed with a separator after it: the directory the entry leads to —
    /// a path with no link in it — or why it leads nowhere.
    pub led_to: Option<std::io::Result<PathBuf>>,
}

/// cr-r47-3, D-2026-11-27-5: where the start `below` names in
/// `canonical_root` stands, for `find -delete` — its directory reached as
/// [`directory_beneath`] reaches one, every link on the way followed
/// beneath the root, and its own entry looked at there by its last name,
/// so that the start's last removal can be held to the directory and the
/// entry the request was read with. `through` — typed with a separator
/// after it — the entry is followed too, BY THE SAME WALK: one count of
/// links for the whole path (cr-r47-2), a link there leading where the
/// system would lead it. A way out of the root is
/// [`leads_out_of_the_root`], a root a link now stands at
/// [`is_the_root_replaced`]; anything else is the system's error for the
/// name that met it. A `below` with no last name is `InvalidInput`. Unix.
#[cfg(unix)]
pub fn start_beneath(
    canonical_root: &Path,
    below: &Path,
    through: bool,
) -> std::io::Result<StartBeneath> {
    use anchored::ByName as _;
    use std::os::unix::ffi::OsStrExt as _;
    let (Some(parent), Some(name)) = (below.parent(), below.file_name()) else {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    };
    let reached = anchored::reach(canonical_root, parent)?;
    let held = reached.directory().version()?;
    let entry = std::ffi::CString::new(name.as_bytes())
        .ok()
        .and_then(|name| reached.directory().met(&name).ok())
        .map(|met| ((met.version.device, met.version.inode), met.kind));
    Ok(StartBeneath {
        directory: canonical_root.join(reached.names()),
        directory_identity: (held.device, held.inode),
        entry,
        led_to: through.then(|| {
            reached
                .beyond(name)
                .map(|led| canonical_root.join(led.names()))
        }),
    })
}

/// The words for an operand that is the module's root itself — the one
/// refusal a removal gives it, typed as the root or reached as it
/// (AC-3; D-2026-11-27-5).
pub const THE_ROOT_ITSELF: &str = "refusing to remove the module's root; name a path inside it";

/// The refusal of an operand that is the root itself, reached through a
/// link typed as a directory — a type of its own, as [`LeavesTheRoot`] is.
/// Made on Unix only, where such a link is followed.
#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
struct TheRootItself;

impl fmt::Display for TheRootItself {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(THE_ROOT_ITSELF)
    }
}

impl std::error::Error for TheRootItself {}

/// Whether `error` is the refusal of an operand that is the root itself
/// ([`THE_ROOT_ITSELF`]): `rm -r HOST:/m/up/`, `up` a link to the module.
pub fn is_the_root_itself(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<TheRootItself>())
}

/// cr-r47-1: the words for a removal refused because a symbolic link now
/// stands at the root's own path, or at a directory above it — the root
/// the removal stays in, resolved to a path with no link in it when the
/// daemon read its module. Nothing is removed: the directory the link
/// points to is no part of the module.
pub const THE_ROOT_REPLACED: &str =
    "the module's root is not the directory the daemon resolved: a symbolic link now stands at \
     its path or on the way to it";

/// The refusal of a removal whose root is no longer the directory it was
/// resolved to (cr-r47-1, [`THE_ROOT_REPLACED`]) — a type of its own, as
/// [`LeavesTheRoot`] is, so that it is told by what it is.
#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
struct TheRootReplaced;

impl fmt::Display for TheRootReplaced {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(THE_ROOT_REPLACED)
    }
}

impl std::error::Error for TheRootReplaced {}

/// Why a removal is refused when a link stands at its root or above it.
/// Not `NotFound` or `NotADirectory`, which `-f` passes over: the refusal
/// is said whatever the options.
#[cfg_attr(not(unix), allow(dead_code))]
fn the_root_replaced() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, TheRootReplaced)
}

/// Whether `error` is the refusal of a removal whose root has been
/// replaced by a link ([`THE_ROOT_REPLACED`]). Unix makes it; elsewhere it
/// is never made.
pub fn is_the_root_replaced(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<TheRootReplaced>())
}

/// `rm`'s words for a directory without `-r`, on every platform.
fn is_a_directory() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::IsADirectory, "Is a directory")
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn remove_operand(
    target: &Path,
    as_directory: bool,
    canonical_root: Option<&Path>,
    options: RmOptions,
    called_off: Option<&dyn Fn() -> bool>,
    keep: Option<Keep<'_>>,
    leave: bool,
    removal: &mut Report<'_>,
) -> Result<(), DeletionError> {
    use anchored::ByName as _;
    use std::os::unix::ffi::OsStrExt as _;

    let called_off = || called_off.is_some_and(|called_off| called_off());
    if called_off() {
        return Err(DeletionError::Cancelled {
            operation: RM_OPERATION,
        });
    }
    let mut own = OwnChanges::default();
    // With `-f`, an operand that is not there is no failure — and neither
    // is one below something that is no directory, as for `rm -f`.
    let absent = |error: &std::io::Error| {
        options.force
            && matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
    };

    let mut frames: Vec<Frame> = Vec::new();
    // cr-r46-6: the operand emptied and left (`empty_what_may_go`): the
    // directory it names, reached as one typed `dir/` is — every link on
    // the way followed, beneath the root — opened, listed and emptied,
    // and never itself removed. Nothing is above it to remove it from.
    if leave {
        let root = canonical_root.unwrap_or(Path::new("/"));
        let target = match std::path::absolute(target) {
            Ok(absolute) => absolute,
            Err(error) => {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
        };
        let Ok(below) = target.strip_prefix(root) else {
            removal.fail(PathBuf::new(), leaves_the_root());
            return Ok(());
        };
        // cr-r50-2: the directory is looked at as ITSELF — by its name in
        // the directory that holds it, a link standing there never followed
        // — and the one opened is shown to be the one the move read before
        // anything in it is visited. It was reached through every link,
        // its own last name too: a module's root put in a link's place,
        // dangling, was "not there" — nothing to remove, the move ended
        // well — and one to the very directory read, moved aside, was
        // emptied through the link.
        let holder = match (below.parent(), below.file_name()) {
            (Some(above), Some(name)) => anchored::reach(root, above).and_then(|reached| {
                Ok((
                    reached.into_directory(),
                    std::ffi::CString::new(name.as_bytes())?,
                ))
            }),
            // The root itself, by its name in the directory above it.
            _ if below.as_os_str().is_empty() => anchored::the_root_as_an_entry(root),
            _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        };
        let (holder, name) = match holder {
            Ok(found) => found,
            // Gone, with the way to it: nothing to remove.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
        };
        let dir = match holder.open_child(&name) {
            Ok(dir) => dir,
            // Not there: nothing to remove.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            // No directory stands there — a link, dangling or not, a file:
            // what does is asked about, as it is (cr-r46-7), and is never
            // gone through or passed over as not there.
            Err(error) if anchored::is_no_directory(&error) => {
                let error = match holder.met(&name) {
                    Ok(met) => keep
                        .and_then(|keep| keep(Path::new(""), &met))
                        .unwrap_or_else(not_a_directory),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => error,
                };
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
            Err(error) => {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
        };
        // cr-r46-7: and it is the directory the move read there. It stays
        // whatever `keep` says of it — nothing landed in it, or something
        // did — unless it is not that one.
        if let Some(error) = keep.and_then(|keep| opened_stays(keep, &dir)) {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        frames.push(Frame {
            relative_path: PathBuf::new(),
            name: c".".to_owned(),
            dir,
            kept: false,
        });
        return empty_frames(
            frames,
            None,
            false,
            keep,
            &mut own,
            &absent,
            &called_off,
            removal,
        );
    }
    let (Some(own_name), Some(name)) = (
        target.file_name(),
        target
            .file_name()
            .and_then(|name| std::ffi::CString::new(name.as_bytes()).ok()),
    ) else {
        removal.fail(
            PathBuf::new(),
            std::io::Error::from(std::io::ErrorKind::InvalidInput),
        );
        return Ok(());
    };
    // D-2026-11-27-5: the operand's directory is where its path leads,
    // every link on the way followed as `rm` follows it — beneath the
    // root, by descriptors, and never out of it (`anchored::reach`).
    let root = canonical_root.unwrap_or(Path::new("/"));
    let absolute;
    let target = if target.is_absolute() {
        target
    } else {
        absolute = match std::path::absolute(target) {
            Ok(absolute) => absolute,
            Err(error) => {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
        };
        absolute.as_path()
    };
    let Some(below) = target
        .parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
    else {
        removal.fail(PathBuf::new(), leaves_the_root());
        return Ok(());
    };
    let reached_above = match anchored::reach(root, below) {
        Ok(reached) => reached,
        Err(error) if absent(&error) => return Ok(()),
        Err(error) => {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
    };
    let above = reached_above.directory();
    let is_dir = match above.is_directory(&name) {
        Ok(is_dir) => is_dir,
        Err(error) if absent(&error) => return Ok(()),
        Err(error) => {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
    };
    // D-2026-11-27-5: a link typed as a directory with `-r` — the
    // directory it leads to, to be emptied as `rm -r link/` empties it.
    let mut led_to = None;
    if !is_dir {
        if !as_directory {
            match remove_asking(keep, &mut own, above, &name, Path::new("")) {
                Ok(()) => removal.removed += 1,
                Err(error) => removal.fail(PathBuf::new(), error),
            }
            return Ok(());
        }
        // cr-r46-7: a move's removal (`keep`) of a source typed as a
        // directory finds no directory there: what stands there now is
        // asked about, as it is — never passed over as not there, never
        // gone through. It was passed over (`-f`), and a source replaced by
        // a file since it was read was "nothing to remove": the move ended
        // well with the source still at its place.
        if let Some(keep) = keep {
            let error = match above.met(&name) {
                Ok(met) => keep(Path::new(""), &met).unwrap_or_else(not_a_directory),
                // Gone since it was looked at: nothing to remove.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => error,
            };
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        // Typed as a directory, and no directory stands there. A link is
        // followed, beneath the root, to what it leads to — by the walk
        // that came here, carried on: one count of links for the whole
        // operand (cr-r47-2).
        let is_link = above.met(&name).is_ok_and(|met| met.kind == MetKind::Link);
        let followed = is_link.then(|| reached_above.beyond(own_name));
        match followed {
            // A link to the root is the root: refused as the root is,
            // whatever the options, and nothing in it touched (AC-3) —
            // told by which directory the link leads to, not its text.
            Some(Ok(reached)) if reached.is_the_root => {
                removal.fail(
                    PathBuf::new(),
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, TheRootItself),
                );
                return Ok(());
            }
            Some(Ok(reached)) if options.recursive => led_to = Some(reached.into_directory()),
            // A directory to `rm` without `-r`, with `-f` too.
            Some(Ok(_)) => {
                removal.fail(PathBuf::new(), is_a_directory());
                return Ok(());
            }
            // Out of the root: refused, whatever the options.
            Some(Err(error)) if leads_out_of_the_root(&error) => {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
            // Not to be followed for another reason than what it leads
            // to: that reason.
            Some(Err(error))
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
            // A file, a link to one, to nothing or round in a ring — no
            // directory, and nothing is removed: `rm`'s words for each.
            _ => {
                let error = not_a_directory();
                if !absent(&error) {
                    removal.fail(PathBuf::new(), error);
                }
                return Ok(());
            }
        }
    }
    if is_dir && !options.recursive {
        removal.fail(PathBuf::new(), is_a_directory());
        return Ok(());
    }
    let through_a_link = led_to.is_some();

    between("opening the operand", Path::new(""));
    let opened = match &led_to {
        // The directory the link leads to, held as it was reached: opened
        // again, to be listed, by itself.
        Some(directory) => directory.open_child(c"."),
        None => above.open_child(&name),
    };
    match opened {
        // cr-r50-2: a move's removal shows the directory it opened to be
        // the source it read before anything in it is visited. It asked of
        // the source once it had emptied it: what was below a directory put
        // in the source's place — the very directories and files read,
        // moved into it — was taken first.
        Ok(dir) => {
            if let Some(error) = keep.and_then(|keep| opened_stays(keep, &dir)) {
                removal.fail(PathBuf::new(), error);
                return Ok(());
            }
            frames.push(Frame {
                relative_path: PathBuf::new(),
                name,
                dir,
                kept: false,
            });
        }
        // cr-r50-2: no directory stands there any more — a link or a file
        // put in its place since it was looked at: what does is asked
        // about, as it is.
        Err(error) if keep.is_some() && anchored::is_no_directory(&error) => {
            let error = match above.met(&name) {
                Ok(met) => keep
                    .and_then(|keep| keep(Path::new(""), &met))
                    .unwrap_or_else(not_a_directory),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => error,
            };
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        // It cannot be read, so it cannot be emptied — and it may be
        // empty: `rm` finds out by removing it (cr-uv2-4). Reached
        // through a link typed `link/`, `rm` tries the link's name as a
        // directory the same way, and with `-f` says nothing of the
        // system's `Not a directory` for it (GNU coreutils 9.12).
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            match directory_stays(keep, above, &name, Path::new("")) {
                Some(stays) => removal.fail(PathBuf::new(), stays),
                None => match above.remove(&name, true) {
                    Ok(()) => removal.removed += 1,
                    Err(removing) if through_a_link && absent(&removing) => {}
                    Err(_) => removal.fail(PathBuf::new(), error),
                },
            }
            return Ok(());
        }
        Err(error) => {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
    }
    empty_frames(
        frames,
        Some(above as &dyn anchored::ByName),
        through_a_link,
        keep,
        &mut own,
        &absent,
        &called_off,
        removal,
    )
}

/// One directory a removal is emptying (`remove_operand`).
#[cfg(unix)]
struct Frame {
    relative_path: PathBuf,
    /// Its name in the directory above it.
    name: std::ffi::CString,
    /// The directory itself, held: listed and emptied through this.
    dir: anchored::Dir,
    /// Something below could not be removed, so this cannot be either.
    kept: bool,
}

/// Empty the directories `frames` holds — the operand's, first — each
/// entry asked of `keep` as [`remove_operand`] says, and remove each
/// directory once it is empty, by its name in the one above it: the
/// operand's own in `above`. With no `above` (cr-r46-6,
/// [`empty_what_may_go`]) the operand is emptied and left.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn empty_frames(
    mut frames: Vec<Frame>,
    above: Option<&dyn anchored::ByName>,
    through_a_link: bool,
    keep: Option<Keep<'_>>,
    own: &mut OwnChanges,
    absent: &dyn Fn(&std::io::Error) -> bool,
    called_off: &dyn Fn() -> bool,
    removal: &mut Report<'_>,
) -> Result<(), DeletionError> {
    use anchored::ByName as _;
    use std::os::unix::ffi::OsStrExt as _;
    while let Some(frame) = frames.last_mut() {
        if removal.unheard || called_off() {
            return Err(DeletionError::Cancelled {
                operation: RM_OPERATION,
            });
        }
        let Some(entry) = frame.dir.next_entry() else {
            // Emptied, or as empty as it will get.
            let Frame {
                relative_path,
                name,
                dir,
                mut kept,
            } = frames.pop().expect("the frame just read");
            drop(dir);
            if !kept {
                // By its name, in the directory that listed it — and, for
                // a move (local-move-loses-uncarried), only a directory
                // its walk read. The operand typed `link/` is the link's
                // name, which `rm` tries as a directory too: the system
                // says what it is (`Not a directory`), and `-f` passes
                // over that. cr-r46-6: an operand to be emptied and left
                // has nothing above it here, and stays.
                let within: &dyn anchored::ByName = match (frames.last(), above) {
                    (Some(frame), _) => &frame.dir,
                    (None, Some(above)) => above,
                    (None, None) => continue,
                };
                let removed = match directory_stays(keep, within, &name, &relative_path) {
                    Some(stays) => Err(stays),
                    None => within.remove(&name, true),
                };
                match removed {
                    Ok(()) => removal.removed += 1,
                    Err(error) if through_a_link && frames.is_empty() && absent(&error) => {}
                    Err(error) => {
                        removal.fail(relative_path, error);
                        kept = true;
                    }
                }
            }
            if let Some(above) = frames.last_mut() {
                above.kept |= kept;
            }
            continue;
        };
        let (name, listed_as_dir) = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let relative_path = frame.relative_path.clone();
                frame.kept = true;
                removal.fail(relative_path, error);
                continue;
            }
        };
        let relative_path = frame
            .relative_path
            .join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        // What the listing says it is; asked of the entry itself — never
        // of what a link points to — where the listing does not say.
        let is_dir = match listed_as_dir {
            Some(is_dir) => Ok(is_dir),
            None => frame.dir.is_directory(&name),
        };
        match is_dir {
            Ok(true) => {
                between("descending", &relative_path);
                match frame.dir.open_child(&name) {
                    Ok(dir) => {
                        frames.push(Frame {
                            relative_path,
                            name,
                            dir,
                            kept: false,
                        });
                        continue;
                    }
                    // No directory stands there any more: whatever does —
                    // a link put in its place — is removed as what it is.
                    Err(error) if anchored::is_no_directory(&error) => {}
                    // Not to be read: removed if it is empty, as `rm`
                    // removes it, and reported if it is not (cr-uv2-4).
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        match directory_stays(keep, &frame.dir, &name, &relative_path) {
                            Some(stays) => {
                                frame.kept = true;
                                removal.fail(relative_path, stays);
                            }
                            None => match frame.dir.remove(&name, true) {
                                Ok(()) => removal.removed += 1,
                                Err(_) => {
                                    frame.kept = true;
                                    removal.fail(relative_path, error);
                                }
                            },
                        }
                        continue;
                    }
                    Err(error) => {
                        frame.kept = true;
                        removal.fail(relative_path, error);
                        continue;
                    }
                }
            }
            Ok(false) => {}
            Err(error) => {
                frame.kept = true;
                removal.fail(relative_path, error);
                continue;
            }
        }
        match remove_asking(keep, own, &frame.dir, &name, &relative_path) {
            Ok(()) => {
                removal.removed += 1;
                between("removed", &relative_path);
            }
            Err(error) => {
                frame.kept = true;
                removal.fail(relative_path, error);
            }
        }
    }
    Ok(())
}

/// local-move-loses-uncarried: why the directory called `name` in
/// `within` — empty, or as empty as it will get — stays, when there is a
/// `keep` to ask: it as it stands by that name now, the entry itself and
/// never what a link there points to. `None` lets it go. With no `keep`,
/// `None`.
#[cfg(unix)]
fn directory_stays(
    keep: Option<Keep<'_>>,
    within: &dyn anchored::ByName,
    name: &std::ffi::CStr,
    relative_path: &Path,
) -> Option<std::io::Error> {
    let keep = keep?;
    match within.met(name) {
        Ok(met) => keep(relative_path, &met),
        Err(error) => Some(error),
    }
}

/// The files one removal has taken a name of while they had others
/// (cr-uv5-3), by which file each is — its device and its number there:
/// the file as it stood before the removal touched it, which is what a
/// move's account holds every one of its names as, and as the removal's
/// latest unlink left it.
///
/// Taking a name changes the file: the time it was last changed moves.
/// Its other names then no longer matched the account, and a move of a
/// file with two names delivered both, left the second at the source as
/// "changed since it was read", and exited 1.
#[cfg(unix)]
#[derive(Default)]
struct OwnChanges {
    files: std::collections::HashMap<(u64, u64), (crate::moved::Version, crate::moved::Version)>,
}

/// Remove the entry called `name` in `within` — one that is no directory
/// — asking `keep` about it first when there is a `keep` (cr-uv3-1): the
/// entry itself, by its name in the directory that is held. `Err` is why
/// it STAYS: `keep` holds it back, it cannot be looked at, or it would
/// not go.
///
/// A file this removal has already taken a name of is asked about AS IT
/// STOOD BEFORE (cr-uv5-3) — but only while it stands exactly as this
/// removal's own unlink left it. Written to, replaced, or changed in any
/// way by anyone else since, it is asked about as it is, and stays.
#[cfg(unix)]
fn remove_asking(
    keep: Option<Keep<'_>>,
    own: &mut OwnChanges,
    within: &dyn anchored::ByName,
    name: &std::ffi::CStr,
    relative_path: &Path,
) -> std::io::Result<()> {
    let Some(keep) = keep else {
        return within.remove(name, false);
    };
    let met = within.met(name)?;
    let file = (met.version.device, met.version.inode);
    let asked = match own.files.get(&file) {
        // cr-uv7-1: and as the file stood before, it is asked about BY ITS
        // CONTENT too. A rewrite of as many bytes whose time was put back,
        // between the two looks at its earlier name, changes nothing a look
        // can see but the time it was last changed — which the removal's
        // own unlink changes anyway. What it holds is read, and the account
        // must hold that; one that cannot be read stays.
        //
        // cr-uv8-1: read AS THE FILE THIS LOOK FOUND — another file put at
        // the name since, or this one written to before the read is done,
        // is not it: unreadable, and it stays.
        Some((before, left)) if met.kind == MetKind::File && met.version == *left => {
            between("reading what a file holds", relative_path);
            Met {
                version: *before,
                content: match within.content_of(name, &met.version) {
                    Ok(digest) => Content::Digest(digest),
                    Err(_) => Content::Unreadable,
                },
                ..met
            }
        }
        _ => met,
    };
    if let Some(error) = keep(relative_path, &asked) {
        return Err(error);
    }
    if met.kind != MetKind::File || met.links <= 1 {
        // Its last name: there is nothing left of it to know.
        own.files.remove(&file);
        return within.remove(name, false);
    }
    // Other names of it stand: how it is left goes on record for them.
    //
    // cr-uv6-1: but only when ALL that changed is the time it was last
    // changed, which is what taking a name does. The file is looked at
    // before its name goes and again after; a write by another hand
    // between those two looks was recorded as part of how the removal
    // left it — and the next name then went as the file that was sent,
    // taking the only copy of what had been written. A file that is
    // another size, or was written at another time, by the second look
    // is one this removal cannot answer for: nothing goes on record, and
    // its other names are asked about as they stand, and stay.
    match within.remove_one_name(name, &met.version)? {
        Some(left) if left_by_an_unlink_alone(&met.version, &left) => {
            own.files.insert(file, (asked.version, left))
        }
        _ => own.files.remove(&file),
    };
    Ok(())
}

/// Whether `left` is `was` with nothing changed but the time it was last
/// changed (cr-uv6-1): the same file, of the same size, written at the
/// same time. Taking one of a file's names does that and no more.
#[cfg(unix)]
fn left_by_an_unlink_alone(was: &crate::moved::Version, left: &crate::moved::Version) -> bool {
    crate::moved::Version {
        ctime_nanos: was.ctime_nanos,
        ..*left
    } == *was
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
fn remove_operand(
    target: &Path,
    as_directory: bool,
    canonical_root: Option<&Path>,
    options: RmOptions,
    called_off: Option<&dyn Fn() -> bool>,
    keep: Option<Keep<'_>>,
    leave: bool,
    removal: &mut Report<'_>,
) -> Result<(), DeletionError> {
    if called_off.is_some_and(|called_off| called_off()) {
        return Err(DeletionError::Cancelled {
            operation: RM_OPERATION,
        });
    }
    // Where the operand lies is checked by its path here, and what the
    // check finds is this operand's failure (cr-uv1-3).
    if let Some(root) = canonical_root {
        if crate::path_safety::verify_contained(root, target).is_err() {
            removal.fail(PathBuf::new(), leaves_the_root());
            return Ok(());
        }
    }
    // ci-win-trailing-separator: what stands there is looked at as the entry
    // itself, by the path without the marks it was typed with: Windows
    // refuses a look at `src\` where `src` is a file (os error 267), and a
    // move's removal of a source put in its place then failed with that
    // error, never asking the move's account what stands there.
    // `as_directory` says how it was typed.
    let metadata = match std::fs::symlink_metadata(crate::path_posix::entry_itself(target)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && options.force => {
            return Ok(());
        }
        Err(error) => {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
    };
    // cr-r46-6: an operand to be emptied and left must be a directory —
    // cr-r46-7: the one the move read there.
    if leave {
        let met = met_by_path(&metadata);
        if let Some(error) = keep.and_then(|keep| stays_other_than_left(keep, &met)) {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        if !metadata.is_dir() {
            removal.fail(PathBuf::new(), not_a_directory());
            return Ok(());
        }
    }
    if !metadata.is_dir() {
        // cr-r46-7: a move's removal of a source typed as a directory
        // finds no directory there: what stands there is asked about, as
        // it is, and never passed over as not there.
        if let (true, Some(keep)) = (as_directory, keep) {
            let error =
                keep(Path::new(""), &met_by_path(&metadata)).unwrap_or_else(not_a_directory);
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        if as_directory {
            // Typed as a directory, and no directory stands there
            // (cr-uv1-1): nothing is removed.
            let through = std::fs::metadata(target).is_ok_and(|found| found.is_dir());
            if !options.recursive && through {
                removal.fail(PathBuf::new(), is_a_directory());
            } else if !options.force {
                removal.fail(PathBuf::new(), not_a_directory());
            }
            return Ok(());
        }
        if let Some(error) = keep.and_then(|keep| keep(Path::new(""), &met_by_path(&metadata))) {
            removal.fail(PathBuf::new(), error);
            return Ok(());
        }
        #[cfg(windows)]
        crate::win_fs::clear_readonly_recursive(target);
        match std::fs::remove_file(target) {
            Ok(()) => removal.removed += 1,
            Err(error) => removal.fail(PathBuf::new(), error),
        }
        return Ok(());
    }
    if !options.recursive {
        removal.fail(PathBuf::new(), is_a_directory());
        return Ok(());
    }
    if let Some(keep) = keep {
        return remove_tree_asking(target, keep, called_off, leave, removal);
    }
    // A recursive removal clears read-only attributes through the tree
    // first, as the purge it replaces did.
    #[cfg(windows)]
    crate::win_fs::clear_readonly_recursive(target);
    // Entries at and below a path, links counted and never followed: a
    // count for the report, never a decision about what is removed.
    let entries = |path: &Path| {
        walkdir::WalkDir::new(path)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .count() as u64
    };
    let before = entries(target);
    // The standard library's removal: anchored to the handles it opens,
    // never to a path looked up twice (cr-uv1-2).
    match std::fs::remove_dir_all(target) {
        Ok(()) => removal.removed += before,
        Err(error) => {
            removal.removed += before.saturating_sub(entries(target));
            removal.fail(PathBuf::new(), error);
        }
    }
    Ok(())
}

/// [`Met`] from what a path's own metadata says (the entry itself).
#[cfg(not(unix))]
fn met_by_path(metadata: &std::fs::Metadata) -> Met {
    let kind = if metadata.file_type().is_file() {
        MetKind::File
    } else if metadata.file_type().is_symlink() {
        MetKind::Link
    } else if metadata.file_type().is_dir() {
        MetKind::Directory
    } else {
        MetKind::Other
    };
    Met {
        kind,
        version: crate::moved::Version::of(metadata),
        links: 1,
        content: Content::NotAsked,
    }
}

/// A tree removed entry by entry, each one that is no directory asked
/// about first (cr-uv3-1), where there is no removal held to a directory's
/// handle. Entries are reached by their paths; what lets one go is that an
/// account holds this path at this size and time, and a path led
/// elsewhere finds no such file.
///
/// With `leave` (cr-r46-6, [`empty_what_may_go`]) `target` itself is
/// emptied and left: it is not asked about, and not removed.
#[cfg(not(unix))]
fn remove_tree_asking(
    target: &Path,
    keep: Keep<'_>,
    called_off: Option<&dyn Fn() -> bool>,
    leave: bool,
    removal: &mut Report<'_>,
) -> Result<(), DeletionError> {
    // The directories that hold something that stayed: they stay too,
    // and are not reported again.
    let mut holding: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for entry in walkdir::WalkDir::new(target)
        .follow_links(false)
        .contents_first(true)
    {
        if removal.unheard || called_off.is_some_and(|called_off| called_off()) {
            return Err(DeletionError::Cancelled {
                operation: RM_OPERATION,
            });
        }
        let stayed = |holding: &mut std::collections::HashSet<PathBuf>, path: &Path| {
            for above in path.ancestors().skip(1) {
                if !above.starts_with(target) || !holding.insert(above.to_path_buf()) {
                    break;
                }
            }
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let path = error.path().unwrap_or(target).to_path_buf();
                stayed(&mut holding, &path);
                let relative_path = path
                    .strip_prefix(target)
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                removal.fail(relative_path, std::io::Error::other(error));
                continue;
            }
        };
        let path = entry.path();
        let relative_path = path
            .strip_prefix(target)
            .unwrap_or(Path::new(""))
            .to_path_buf();
        if entry.file_type().is_dir() {
            if holding.contains(path) || (leave && entry.depth() == 0) {
                continue;
            }
            // local-move-loses-uncarried: a directory is asked about too,
            // before it goes — one the move did not read stays.
            let stays = match std::fs::symlink_metadata(path) {
                Ok(metadata) => keep(&relative_path, &met_by_path(&metadata)),
                Err(error) => Some(error),
            };
            if let Some(error) = stays {
                stayed(&mut holding, path);
                removal.fail(relative_path, error);
                continue;
            }
            match std::fs::remove_dir(path) {
                Ok(()) => removal.removed += 1,
                Err(error) => {
                    stayed(&mut holding, path);
                    removal.fail(relative_path, error);
                }
            }
            continue;
        }
        let stays = match std::fs::symlink_metadata(path) {
            Ok(metadata) => keep(&relative_path, &met_by_path(&metadata)),
            Err(error) => Some(error),
        };
        if let Some(error) = stays {
            stayed(&mut holding, path);
            removal.fail(relative_path, error);
            continue;
        }
        #[cfg(windows)]
        crate::win_fs::clear_readonly_recursive(path);
        match std::fs::remove_file(path) {
            Ok(()) => removal.removed += 1,
            Err(error) => {
                stayed(&mut holding, path);
                removal.fail(relative_path, error);
            }
        }
    }
    Ok(())
}

/// A moment between a check and the act it guards, for a test to change
/// the tree in: `stage` says which, `path` what is about to be opened.
#[cfg(unix)]
fn between(_stage: &'static str, _path: &Path) {
    #[cfg(test)]
    BETWEEN.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(_stage, _path);
        }
    });
}

#[cfg(all(test, unix))]
type Between = Box<dyn FnMut(&'static str, &Path)>;

/// What a test of another module does between a check and the act it
/// guards ([`between`]), on this thread, until the value returned is
/// dropped.
#[cfg(all(test, unix))]
pub(crate) fn between_each_in_tests(hook: impl FnMut(&'static str, &Path) + 'static) -> impl Drop {
    struct Cleared;
    impl Drop for Cleared {
        fn drop(&mut self) {
            BETWEEN.with(|between| between.borrow_mut().take());
        }
    }
    BETWEEN.with(|between| *between.borrow_mut() = Some(Box::new(hook)));
    Cleared
}

#[cfg(all(test, unix))]
thread_local! {
    static BETWEEN: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
}

/// Directories held open, and everything done through them by name
/// (cr-uv1-2). Unix only.
#[cfg(unix)]
mod anchored {
    use std::collections::VecDeque;
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
    use std::path::{Component, Path};
    use std::ptr::NonNull;

    #[cfg(not(target_os = "linux"))]
    use libc::{fstat, fstatat, readdir, stat};
    #[cfg(target_os = "linux")]
    use libc::{fstat64 as fstat, fstatat64 as fstatat, readdir64 as readdir, stat64 as stat};

    /// How a directory is opened to be SEARCHED and no more (cr-uv2-4):
    /// entries in it can then be opened, looked at and removed by name,
    /// and it need not be readable. That is all `rm` asks of the
    /// directories on the way to its operand; each of them was opened to
    /// be read, so a file in a directory of mode 0300 — which `rm`
    /// removes — was `Permission denied`. Where the system has no such
    /// way to open a directory, it is opened to be read, as before.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const TO_SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    const TO_SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    )))]
    const TO_SEARCH: libc::c_int = libc::O_RDONLY;

    /// How a file is HELD and no more (cr-uv5-3): looked at through what
    /// is held, whatever becomes of its name, and never read. Where the
    /// system has no such way to open a file, it is opened to be read,
    /// without waiting on it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const TO_HOLD: libc::c_int = libc::O_PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const TO_HOLD: libc::c_int = libc::O_RDONLY | libc::O_NONBLOCK;

    /// A file as the system's record of it says it stands — what
    /// `moved::Version::of` reads from the standard library's record of
    /// the same call (cr-uv4-1).
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    fn version_of(found: &stat) -> crate::moved::Version {
        crate::moved::Version {
            size: u64::try_from(found.st_size).unwrap_or(0),
            mtime_nanos: i128::from(found.st_mtime) * 1_000_000_000
                + i128::from(found.st_mtime_nsec),
            ctime_nanos: i128::from(found.st_ctime) * 1_000_000_000
                + i128::from(found.st_ctime_nsec),
            device: found.st_dev as u64,
            inode: found.st_ino as u64,
        }
    }

    /// The file `held` is, as it stands now.
    fn version_held(held: &OwnedFd) -> io::Result<crate::moved::Version> {
        let mut found = std::mem::MaybeUninit::<stat>::uninit();
        // SAFETY: `held` is an open descriptor for the length of the call
        // and `found` is room for one record.
        if unsafe { fstat(held.as_raw_fd(), found.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so the record is filled in.
        Ok(version_of(&unsafe { found.assume_init() }))
    }

    /// What is done IN an open directory, by a name there: the directory
    /// is found once, when it is opened, and never looked up again.
    pub(super) trait ByName {
        /// The open directory. It stays open while `self` lives.
        fn descriptor(&self) -> RawFd;

        /// The directory called `name` here, opened to be listed and
        /// emptied — itself, never what a link by that name points to.
        fn open_child(&self, name: &CStr) -> io::Result<Dir> {
            // SAFETY: the descriptor is this open directory's for the
            // length of the call and `name` is a NUL-terminated string
            // that outlives it; `openat` reads both and keeps neither.
            let fd = unsafe {
                libc::openat(
                    self.descriptor(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            Dir::from_descriptor(fd)
        }

        /// Whether the entry called `name` in this directory is a
        /// directory — the entry itself, a link being a link.
        fn is_directory(&self, name: &CStr) -> io::Result<bool> {
            let mut found = std::mem::MaybeUninit::<stat>::uninit();
            // SAFETY: the descriptor is this open directory's, `name` is a
            // NUL-terminated string and `found` is room for one record,
            // all for the length of the call.
            let answered = unsafe {
                fstatat(
                    self.descriptor(),
                    name.as_ptr(),
                    found.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if answered != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call succeeded, so the record is filled in.
            let mode = unsafe { found.assume_init() }.st_mode;
            Ok(mode & libc::S_IFMT == libc::S_IFDIR)
        }

        /// What the entry called `name` here is — the entry itself, a
        /// link being a link — with its size and its modification time
        /// (cr-uv3-1): what a move's account knows a file by.
        fn met(&self, name: &CStr) -> io::Result<super::Met> {
            let mut found = std::mem::MaybeUninit::<stat>::uninit();
            // SAFETY: as in `is_directory`.
            let answered = unsafe {
                fstatat(
                    self.descriptor(),
                    name.as_ptr(),
                    found.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if answered != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call succeeded, so the record is filled in.
            let found = unsafe { found.assume_init() };
            let kind = match found.st_mode & libc::S_IFMT {
                libc::S_IFREG => super::MetKind::File,
                libc::S_IFLNK => super::MetKind::Link,
                libc::S_IFDIR => super::MetKind::Directory,
                _ => super::MetKind::Other,
            };
            #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
            let links = found.st_nlink as u64;
            // TREE_FIDELITY D11 (slice 5): what a link holds, read here — in
            // this directory, by its name (`readlinkat`), never through it:
            // a move's account holds a link with its target.
            let content = if kind == super::MetKind::Link {
                match self.link_target(name) {
                    Ok(target) => super::Content::Digest(crate::moved::link_target_digest(&target)),
                    Err(_) => super::Content::Unreadable,
                }
            } else {
                super::Content::NotAsked
            };
            Ok(super::Met {
                kind,
                version: version_of(&found),
                links,
                content,
            })
        }

        /// TREE_FIDELITY D11 (slice 5): what the link called `name` here
        /// holds, as bytes — read in this directory (`readlinkat`).
        fn link_target(&self, name: &CStr) -> io::Result<Vec<u8>> {
            let mut held = vec![0u8; libc::PATH_MAX as usize + 1];
            // SAFETY: the directory is open for the call, the name is a
            // NUL-terminated string and `held` a buffer of the length given,
            // each outliving it.
            let read = unsafe {
                libc::readlinkat(
                    self.descriptor(),
                    name.as_ptr(),
                    held.as_mut_ptr().cast(),
                    held.len(),
                )
            };
            if read < 0 {
                return Err(io::Error::last_os_error());
            }
            held.truncate(read as usize);
            Ok(held)
        }

        /// cr-uv7-1: the digest of what the regular file called `name`
        /// here holds — itself, never what a link by that name names —
        /// read as `version`, the file that was looked at (cr-uv8-1).
        fn content_of(&self, name: &CStr, version: &crate::moved::Version) -> io::Result<[u8; 32]> {
            // SAFETY: as in `open_child`.
            let fd = unsafe {
                libc::openat(
                    self.descriptor(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` was opened just above, is valid, and nothing
            // else owns it.
            let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            crate::moved::content_of(&file, version)
        }

        /// Remove the file called `name` here — a file with other names —
        /// and say how it stands with this name gone (cr-uv5-3).
        ///
        /// The file is held by `name` first, and must be `was`: the file
        /// that was looked at and let go. Anything else there by now is
        /// left where it is, and that is the error. `None` when the file
        /// could not be held — a system that holds no file without
        /// reading it, and a file that may not be read — or looked at once
        /// its name had gone: the name is removed all the same, and the
        /// file's other names stay, as those of any changed file do.
        fn remove_one_name(
            &self,
            name: &CStr,
            was: &crate::moved::Version,
        ) -> io::Result<Option<crate::moved::Version>> {
            // SAFETY: as in `open_child`.
            let fd = unsafe {
                libc::openat(
                    self.descriptor(),
                    name.as_ptr(),
                    TO_HOLD | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return self.remove(name, false).map(|()| None);
            }
            // SAFETY: `fd` was opened just above, is valid, and nothing
            // else owns it.
            let held = unsafe { OwnedFd::from_raw_fd(fd) };
            if version_held(&held)? != *was {
                return Err(io::Error::other("it has changed since it was read"));
            }
            super::between(
                "unlinking a name",
                Path::new(std::ffi::OsStr::from_bytes(name.to_bytes())),
            );
            self.remove(name, false)?;
            Ok(version_held(&held).ok())
        }

        /// Where the link called `name` here points: its text, as the
        /// directory holds it.
        fn link_text(&self, name: &CStr) -> io::Result<std::path::PathBuf> {
            use std::os::unix::ffi::OsStringExt as _;
            let mut buffer = vec![0u8; 256];
            loop {
                // SAFETY: the descriptor is this open directory's and `name`
                // a NUL-terminated string, both for the length of the call;
                // `buffer` is writable for its length, and the call writes
                // at most that many bytes.
                let read = unsafe {
                    libc::readlinkat(
                        self.descriptor(),
                        name.as_ptr(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                let Ok(read) = usize::try_from(read) else {
                    return Err(io::Error::last_os_error());
                };
                if read < buffer.len() {
                    buffer.truncate(read);
                    return Ok(std::ffi::OsString::from_vec(buffer).into());
                }
                buffer.resize(buffer.len() * 2, 0);
            }
        }

        /// Remove the entry called `name` in this directory: an empty
        /// directory when `directory`, anything else otherwise — a link
        /// as the link it is.
        fn remove(&self, name: &CStr, directory: bool) -> io::Result<()> {
            let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
            // SAFETY: the descriptor is this open directory's for the
            // length of the call, and `name` is a NUL-terminated string
            // that outlives it; `unlinkat` reads both and keeps neither.
            if unsafe { libc::unlinkat(self.descriptor(), name.as_ptr(), flags) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    /// A directory on the way to an operand: searched, and never listed
    /// (cr-uv2-4). It needs no permission to be read.
    pub(super) struct Passage {
        fd: OwnedFd,
    }

    impl Passage {
        /// cr-r47-1: the root a removal stays in — an absolute path with
        /// no link in it, resolved when the module was read — opened from
        /// `/` one name at a time, each IN the one before it and never
        /// through a link, as `crate::held::directory_unlinked` opens a
        /// directory; held to be searched. It was opened by its path, which
        /// the system resolves through any link: the root, or a directory
        /// above it, made a link since it was resolved led every removal
        /// into the directory the link points to. A link met on the way is
        /// that refusal ([`super::THE_ROOT_REPLACED`]) — told apart from
        /// anything else that is no directory by a look at the name in the
        /// directory held above it — and anything else the system's error
        /// for the name that met it. A relative root is opened by its path.
        pub(super) fn open_root(root: &Path) -> io::Result<Self> {
            if !root.is_absolute() {
                return Self::open_path(root);
            }
            let mut held = Self::open_path(Path::new("/"))?;
            for component in root.components() {
                let name = match component {
                    Component::RootDir => continue,
                    Component::Normal(name) => CString::new(name.as_bytes())?,
                    _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
                };
                held = match held.through(&name) {
                    Ok(next) => next,
                    Err(error) if is_no_directory(&error) => {
                        return Err(match held.met(&name) {
                            Ok(met) if met.kind == super::MetKind::Link => {
                                super::the_root_replaced()
                            }
                            _ => error,
                        });
                    }
                    Err(error) => return Err(error),
                };
            }
            Ok(held)
        }

        /// The directory `below` names in this one — a path with no link
        /// in it, reached without trusting what a path names twice — each
        /// name opened IN the one before it and never through a link; this
        /// directory itself, held once more, when `below` is empty. A
        /// directory replaced by a link after the path was resolved is
        /// therefore an error here, not a way out.
        pub(super) fn below(&self, below: &Path) -> io::Result<Self> {
            let mut dir = self.try_clone()?;
            for component in below.components() {
                let Component::Normal(name) = component else {
                    return Err(io::Error::from(io::ErrorKind::InvalidInput));
                };
                dir = dir.through(&CString::new(name.as_bytes())?)?;
            }
            Ok(dir)
        }

        /// TREE_FIDELITY D10 (slice 2): a directory someone else reached
        /// and holds — `fd`, its own descriptor for it.
        pub(super) fn held(fd: OwnedFd) -> Self {
            Self { fd }
        }

        /// The same directory, held once more: a descriptor of its own
        /// for the same open directory, whatever has become of its path.
        pub(super) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                fd: self.fd.try_clone()?,
            })
        }

        /// The directory at `path`.
        fn open_path(path: &Path) -> io::Result<Self> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: `path` is a NUL-terminated string that outlives the
            // call; `open` reads it and keeps nothing.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    TO_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            Self::from_descriptor(fd)
        }

        /// The directory called `name` IN this one — itself, never what a
        /// link by that name points to — to be passed through in turn.
        fn through(&self, name: &CStr) -> io::Result<Self> {
            // SAFETY: the descriptor is this open directory's for the
            // length of the call and `name` is a NUL-terminated string
            // that outlives it; `openat` reads both and keeps neither.
            let fd = unsafe {
                libc::openat(
                    self.descriptor(),
                    name.as_ptr(),
                    TO_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            Self::from_descriptor(fd)
        }

        fn from_descriptor(fd: RawFd) -> io::Result<Self> {
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is an open descriptor that nothing else owns.
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }

        /// This directory, as it stands (cr-uv10-2).
        pub(super) fn version(&self) -> io::Result<crate::moved::Version> {
            version_held(&self.fd)
        }

        /// Which directory this is: its device, and its number there.
        fn identity(&self) -> io::Result<(u64, u64)> {
            self.version().map(|held| (held.device, held.inode))
        }
    }

    impl ByName for Passage {
        fn descriptor(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    /// TREE_FIDELITY D10 (slice 2): which directory `below` names beneath
    /// the one `held` holds — each name opened in the one before it, never
    /// through a link — by its device and number; `held` itself when
    /// `below` is empty.
    pub(super) fn identity_beneath(held: &OwnedFd, below: &Path) -> io::Result<(u64, u64)> {
        let mut here: Option<Passage> = None;
        for component in below.components() {
            let Component::Normal(name) = component else {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            };
            let name = CString::new(name.as_bytes())?;
            // SAFETY: the descriptor is open for the length of the call and
            // `name` is a NUL-terminated string that outlives it; `openat`
            // reads both and keeps neither.
            let fd = unsafe {
                libc::openat(
                    here.as_ref().map_or(held.as_raw_fd(), ByName::descriptor),
                    name.as_ptr(),
                    TO_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            here = Some(Passage::from_descriptor(fd)?);
        }
        let version = match &here {
            Some(reached) => reached.version()?,
            None => version_held(held)?,
        };
        Ok((version.device, version.inode))
    }

    /// How many links one path's resolution follows before the system
    /// refuses it (`ELOOP`): Linux's 40; elsewhere — macOS and the BSDs,
    /// `MAXSYMLINKS` — 32. The count a copy's resolution keeps too
    /// (`copy::file_copy::resume::MAX_FOLLOWED_LINKS`).
    pub(super) const MOST_LINKS: usize = if cfg!(target_os = "linux") { 40 } else { 32 };

    /// D-2026-11-27-5: the directory `below` names in `root` — a path
    /// with no link in it — with EVERY LINK ON THE WAY FOLLOWED, as the
    /// system follows one for `rm` and `find` on its own disk, and never
    /// out of `root`. Returned held to be searched, with its names below
    /// `root`: a path with no link in it.
    ///
    /// It is followed by descriptors, never by a path. Each name is looked
    /// up IN the directory reached before it and entered there, never
    /// through a link. A link is read where it stands, and its text walked
    /// in its place: a relative one from the directory that holds it, an
    /// absolute one from `/`. `..` is walked back by the names the walk
    /// came down — found again from the root held, and only while each is still
    /// the directory it came through — and never asked of the system, so
    /// a directory moved meanwhile leads nowhere new.
    ///
    /// Where the walk stands OUTSIDE `root` — an absolute link's text, or
    /// `..` above `root` — it stands among `root`'s own ancestors, known by
    /// their names alone (`root` has no link in it, so neither has any of
    /// them), and NOTHING there is looked up: a name that is not the next
    /// on the way down to `root` leads out of it, and that is the refusal
    /// ([`super::leaves_the_root`]). So a link to `/etc` is refused without
    /// a look at `/etc`, and a link to `root`'s own path, or to `../m/x`
    /// from `root` called `m`, is walked back in. A link that names `root`
    /// by another path of its own — through a link outside it — is
    /// refused: finding that out would mean looking outside.
    ///
    /// A name that is no directory is the system's `Not a directory`; one
    /// that is not there, `No such file or directory`; more links than the
    /// system follows, `Too many levels of symbolic links` — each the
    /// error of the call that met it.
    ///
    /// cr-r47-1: `root` itself is opened from `/` one name at a time and
    /// never through a link ([`Passage::open_root`]) — a link standing at
    /// it, or above it, is that refusal — and THAT descriptor is the root
    /// for the whole walk: every step back up and every return to it at an
    /// absolute link begins from it, never from its path again. The root's
    /// path made a link while the walk runs leads nowhere new.
    pub(super) fn reach<'a>(root: &'a Path, below: &Path) -> io::Result<Reached<'a>> {
        let mut rest: VecDeque<OsString> = VecDeque::new();
        for component in below.components() {
            match component {
                Component::Normal(name) => rest.push_back(name.to_os_string()),
                Component::ParentDir => rest.push_back("..".into()),
                Component::CurDir => {}
                _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
            }
        }
        let root_held = Passage::open_root(root)?;
        let root_identity = root_held.identity()?;
        Reach {
            root,
            here: root_held.try_clone()?,
            root_held,
            root_identity,
            names: Vec::new(),
            ids: Vec::new(),
            outside: None,
            links: 0,
        }
        .walk(rest)
    }

    /// Where [`reach`] led: the walk, stood there.
    pub(super) struct Reached<'a> {
        walk: Reach<'a>,
        /// It IS the root — told by which directory it is, the one the
        /// walk began in, not by its names (D-2026-11-27-5, AC-3).
        pub(super) is_the_root: bool,
    }

    impl<'a> Reached<'a> {
        /// The directory, held to be searched.
        pub(super) fn directory(&self) -> &Passage {
            &self.walk.here
        }

        /// The directory, kept.
        pub(super) fn into_directory(self) -> Passage {
            self.walk.here
        }

        /// Its names below the root: a path with no link in it.
        pub(super) fn names(&self) -> std::path::PathBuf {
            self.walk.names.iter().collect()
        }

        /// cr-r47-2: the walk carried on from here through `name` — the
        /// operand's own last name, a link typed with a separator after it
        /// — as ONE resolution with the way that led here: every link
        /// followed on the way counts toward the most the system follows,
        /// as it counts when it resolves the whole path at once. The name
        /// was followed by a walk of its own from the root, with a count of
        /// its own: 25 links on the way and 16 at the name, which the
        /// system refuses as too many, were followed, and what the last led
        /// to was removed. This walk is left where it stands.
        pub(super) fn beyond(&self, name: &OsStr) -> io::Result<Reached<'a>> {
            Reach {
                root: self.walk.root,
                root_held: self.walk.root_held.try_clone()?,
                root_identity: self.walk.root_identity,
                here: self.walk.here.try_clone()?,
                names: self.walk.names.clone(),
                ids: self.walk.ids.clone(),
                outside: None,
                links: self.walk.links,
            }
            .walk(VecDeque::from([name.to_os_string()]))
        }
    }

    /// A walk [`reach`] makes.
    struct Reach<'a> {
        root: &'a Path,
        /// The root, held as it was opened when the walk began (cr-r47-1):
        /// where every step back up, and every return at an absolute link,
        /// begins.
        root_held: Passage,
        /// Which directory the root is.
        root_identity: (u64, u64),
        /// The directory it stands in, held; `root` while it is outside.
        here: Passage,
        /// The names of the directories it came down below `root`.
        names: Vec<std::ffi::OsString>,
        /// Which directory each of `names` was when it was entered.
        ids: Vec<(u64, u64)>,
        /// Where it stands when it is out of `root`: one of `root`'s
        /// ancestors, by its path.
        outside: Option<std::path::PathBuf>,
        /// Links followed so far.
        links: usize,
    }

    impl<'a> Reach<'a> {
        /// Every name of `rest` walked in turn — and the names each link
        /// puts in its place — to where they lead.
        fn walk(mut self, mut rest: VecDeque<OsString>) -> io::Result<Reached<'a>> {
            while let Some(name) = rest.pop_front() {
                if cfg!(test) {
                    let at: std::path::PathBuf = self.names.iter().collect();
                    super::between("reaching", &at.join(&name));
                }
                self.step(name, &mut rest)?;
            }
            if self.outside.is_some() {
                return Err(super::leaves_the_root());
            }
            let is_the_root = self.here.identity()? == self.root_identity;
            Ok(Reached {
                walk: self,
                is_the_root,
            })
        }

        /// One name of the path, the names a link puts in place of
        /// itself going to the front of `rest`.
        fn step(&mut self, name: OsString, rest: &mut VecDeque<OsString>) -> io::Result<()> {
            if name.is_empty() || name == "." {
                return Ok(());
            }
            if let Some(at) = self.outside.as_mut() {
                // Among `root`'s ancestors, by name: nothing is looked up.
                if name == ".." {
                    at.pop();
                    return Ok(());
                }
                at.push(&name);
                if at.as_path() == self.root {
                    self.outside = None;
                    return self.back_to_root();
                }
                if self.root.starts_with(at.as_path()) {
                    return Ok(());
                }
                return Err(super::leaves_the_root());
            }
            if name == ".." {
                return self.up();
            }
            let c_name = CString::new(name.as_bytes())?;
            match self.here.through(&c_name) {
                Ok(next) => {
                    let identity = next.identity()?;
                    self.names.push(name);
                    self.ids.push(identity);
                    self.here = next;
                    Ok(())
                }
                // A link stands there — or something else that is no
                // directory, whose error this is.
                Err(error) if is_no_directory(&error) => {
                    if self.here.met(&c_name)?.kind != super::MetKind::Link {
                        return Err(error);
                    }
                    self.links += 1;
                    if self.links > MOST_LINKS {
                        return Err(io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    let text = self.here.link_text(&c_name)?;
                    if text.is_absolute() {
                        if self.root == Path::new("/") {
                            self.back_to_root()?;
                        } else {
                            self.outside = Some(std::path::PathBuf::from("/"));
                        }
                    }
                    let spliced: Vec<std::ffi::OsString> = text
                        .components()
                        .filter_map(|component| match component {
                            Component::Normal(name) => Some(name.to_os_string()),
                            Component::ParentDir => Some("..".into()),
                            _ => None,
                        })
                        .collect();
                    for name in spliced.into_iter().rev() {
                        rest.push_front(name);
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }

        /// `..`: the directory above, found again from the root held by
        /// the names that came down to it — the one it came through, or an
        /// error. Above `root`, its parent, by name.
        fn up(&mut self) -> io::Result<()> {
            if self.names.pop().is_none() {
                if let Some(parent) = self.root.parent() {
                    self.outside = Some(parent.to_path_buf());
                }
                return Ok(());
            }
            self.ids.pop();
            let mut here = self.root_held.try_clone()?;
            for name in &self.names {
                here = here.through(&CString::new(name.as_bytes())?)?;
            }
            if let Some(&came_through) = self.ids.last() {
                if here.identity()? != came_through {
                    return Err(io::Error::other(
                        "a directory on the way was moved while the path was followed",
                    ));
                }
            }
            self.here = here;
            Ok(())
        }

        /// Back in `root` itself: the root held.
        fn back_to_root(&mut self) -> io::Result<()> {
            self.here = self.root_held.try_clone()?;
            self.names.clear();
            self.ids.clear();
            Ok(())
        }
    }

    /// One directory being listed and emptied. Its entries are listed
    /// from it, opened in it and removed from it, each by its name there.
    pub(super) struct Dir {
        /// The listing stream; it owns the descriptor.
        stream: NonNull<libc::DIR>,
        /// The listing has ended, or failed and will not be read again.
        ended: bool,
    }

    impl ByName for Dir {
        fn descriptor(&self) -> RawFd {
            // SAFETY: the stream is open until this value is dropped.
            unsafe { libc::dirfd(self.stream.as_ptr()) }
        }
    }

    impl Dir {
        /// cr-r50-2: this directory as it stands — the one that was
        /// opened, whatever its name leads to by now.
        pub(super) fn version(&self) -> io::Result<crate::moved::Version> {
            let mut found = std::mem::MaybeUninit::<stat>::uninit();
            // SAFETY: the descriptor is this open directory's for the
            // length of the call and `found` is room for one record.
            if unsafe { fstat(self.descriptor(), found.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call succeeded, so the record is filled in.
            Ok(version_of(&unsafe { found.assume_init() }))
        }

        fn from_descriptor(fd: RawFd) -> io::Result<Self> {
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is an open directory descriptor this function
            // owns; on success the stream owns it, on failure it is
            // closed here and used no more.
            match NonNull::new(unsafe { libc::fdopendir(fd) }) {
                Some(stream) => Ok(Self {
                    stream,
                    ended: false,
                }),
                None => {
                    let error = io::Error::last_os_error();
                    // SAFETY: as above — still this function's descriptor.
                    unsafe { libc::close(fd) };
                    Err(error)
                }
            }
        }

        /// The next entry of this directory: its name, and whether it is
        /// a directory where the listing says (`None` where it does not).
        /// `.` and `..` are passed over. After the end, or an error —
        /// given once — there is nothing more.
        pub(super) fn next_entry(&mut self) -> Option<io::Result<(CString, Option<bool>)>> {
            loop {
                if self.ended {
                    return None;
                }
                let told_apart = clear_errno();
                // SAFETY: the stream is open, and no other call reads it
                // while this one does (`&mut self`).
                let entry = unsafe { readdir(self.stream.as_ptr()) };
                if entry.is_null() {
                    self.ended = true;
                    let error = io::Error::last_os_error();
                    return match error.raw_os_error() {
                        Some(code) if told_apart && code != 0 => Some(Err(error)),
                        _ => None,
                    };
                }
                // SAFETY: a non-null entry points at a record valid until
                // the next read of this stream; its name is NUL-terminated
                // within it. The name is copied before that next read.
                let (name, kind) = unsafe {
                    (
                        CStr::from_ptr(std::ptr::addr_of!((*entry).d_name).cast()).to_owned(),
                        (*entry).d_type,
                    )
                };
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let is_dir = match kind {
                    libc::DT_DIR => Some(true),
                    libc::DT_UNKNOWN => None,
                    _ => Some(false),
                };
                return Some(Ok((name, is_dir)));
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            // SAFETY: the stream is open and is not used after this.
            unsafe { libc::closedir(self.stream.as_ptr()) };
        }
    }

    /// cr-r50-2: `root` as an entry of the directory that holds it — that
    /// directory, opened a name at a time and never through a link, as the
    /// root itself is (cr-r47-1), and `root`'s own name in it — so that
    /// `root` itself is looked at, and opened, by its name, a link standing
    /// there never followed. A root with no name (`/`) is no link: it is
    /// held itself, as `.` in itself.
    pub(super) fn the_root_as_an_entry(root: &Path) -> io::Result<(Passage, CString)> {
        match (root.parent(), root.file_name()) {
            (Some(holder), Some(name)) => {
                Ok((Passage::open_root(holder)?, CString::new(name.as_bytes())?))
            }
            _ => Ok((Passage::open_path(root)?, c".".to_owned())),
        }
    }

    /// The error of opening, as a directory and never through a link, a
    /// name that is no directory: a link stands there (`ELOOP`, or
    /// `EMLINK` on some systems), or something else does (`ENOTDIR`).
    pub(super) fn is_no_directory(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(libc::ENOTDIR | libc::ELOOP | libc::EMLINK)
        )
    }

    /// Reset `errno`, so that nothing from `readdir` can be told apart:
    /// the end of the listing, or an error. `false` where this build does
    /// not know how — the listing then just ends, and a directory left
    /// with entries in it fails to be removed and is reported so.
    fn clear_errno() -> bool {
        #[cfg(any(target_os = "linux", target_os = "emscripten", target_os = "redox"))]
        // SAFETY: the pointer is this thread's own `errno`.
        unsafe {
            *libc::__errno_location() = 0;
            return true;
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "freebsd"
        ))]
        // SAFETY: the pointer is this thread's own `errno`.
        unsafe {
            *libc::__error() = 0;
            return true;
        }
        #[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
        // SAFETY: the pointer is this thread's own `errno`.
        unsafe {
            *libc::__errno() = 0;
            return true;
        }
        #[allow(unreachable_code)]
        false
    }
}

#[cfg(test)]
mod rm_tests {
    //! `remove_as_rm`: one operand, as `rm` treats it
    //! (UTILITY_VERBS_LOCAL_PARITY slice 2). Where the system has the
    //! reference, the end-to-end guards compare with it.
    use super::*;
    use std::fs;

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["dir/sub/deep", "empty"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["a.txt", "dir/x.txt", "dir/sub/y.txt", "dir/sub/deep/z.txt"] {
            fs::write(root.join(file), b"x").unwrap();
        }
        (tmp, root)
    }

    fn rm(root: &Path, rel: &str, recursive: bool, force: bool) -> Removal {
        typed(root, rel, false, recursive, force)
    }

    /// The same, for an operand typed with a separator after it or not.
    fn typed(root: &Path, rel: &str, as_directory: bool, recursive: bool, force: bool) -> Removal {
        remove_as_rm(
            &root.join(rel),
            as_directory,
            Some(root),
            RmOptions { recursive, force },
            None,
        )
        .expect("an answer about the operand")
    }

    /// cr-uv1-1: an operand typed as a directory — `doc/` — is removed
    /// only if it is one. A file typed so is `Not a directory` and stays
    /// (`blit rm HOST:/m/doc/` unlinked it); `-f` passes over that as it
    /// does a missing operand, and the file still stays. A directory typed
    /// so is treated as any directory. Each row is what `rm` 9.12 does.
    #[test]
    fn an_operand_typed_as_a_directory_is_removed_only_if_it_is_one() {
        use std::io::ErrorKind::{IsADirectory, NotADirectory, NotFound};
        for (rel, recursive, force, kind) in [
            ("a.txt", false, false, Some(NotADirectory)),
            ("a.txt", true, false, Some(NotADirectory)),
            ("a.txt", false, true, None),
            ("a.txt", true, true, None),
            ("empty", false, false, Some(IsADirectory)),
            ("nothing-here", true, false, Some(NotFound)),
            ("nothing-here", true, true, None),
        ] {
            let (_tmp, root) = tree();
            let removal = typed(&root, rel, true, recursive, force);
            let found: Vec<_> = removal.failures.iter().map(|f| f.error.kind()).collect();
            let expected: Vec<_> = kind.into_iter().collect();
            assert_eq!(
                found, expected,
                "{rel}/ recursive {recursive} force {force}"
            );
            assert_eq!(removal.removed, 0, "{rel}/");
            assert!(root.join("a.txt").exists() && root.join("empty").exists());
        }
        let (_tmp, root) = tree();
        let words = typed(&root, "a.txt", true, false, false);
        assert_eq!(
            crate::disk_usage::os_reason(&words.failures[0].error),
            "Not a directory"
        );
        // A directory typed as one goes, with `-r`, like any other.
        let gone = typed(&root, "dir", true, true, false);
        assert!(gone.failures.is_empty() && !root.join("dir").exists());
        assert_eq!(gone.removed, 6);
    }

    /// D-2026-11-27-5 (it was cr-uv1-1's deliberate difference): a link
    /// typed as a directory — `link/` — is followed, as `rm` follows it
    /// (GNU coreutils 9.12, measured 2026-11-27). To a directory: `Is a
    /// directory` without `-r`, `-f` or not, and nothing touched; with
    /// `-r` what is in the directory goes, and then the link is tried as a
    /// directory, `Not a directory`, which `-f` passes over — the link and
    /// the directory stand. To a file, to nothing, or round in a ring:
    /// `Not a directory`, and nothing touched.
    #[cfg(unix)]
    #[test]
    fn a_link_typed_as_a_directory_is_followed_as_rm_follows_it() {
        use std::io::ErrorKind::{IsADirectory, NotADirectory};
        for (link, recursive, force, kind, emptied) in [
            ("to-dir", false, false, Some(IsADirectory), false),
            ("to-dir", false, true, Some(IsADirectory), false),
            ("to-dir", true, false, Some(NotADirectory), true),
            ("to-dir", true, true, None, true),
            ("chain", true, false, Some(NotADirectory), true),
            ("to-file", false, false, Some(NotADirectory), false),
            ("to-file", true, false, Some(NotADirectory), false),
            ("to-file", true, true, None, false),
            ("to-nothing", true, false, Some(NotADirectory), false),
            ("to-nothing", true, true, None, false),
            ("loop", false, false, Some(NotADirectory), false),
            ("loop", true, false, Some(NotADirectory), false),
            ("loop", true, true, None, false),
        ] {
            let (_tmp, root) = tree();
            std::os::unix::fs::symlink("dir", root.join("to-dir")).unwrap();
            std::os::unix::fs::symlink("to-dir", root.join("chain")).unwrap();
            std::os::unix::fs::symlink("a.txt", root.join("to-file")).unwrap();
            std::os::unix::fs::symlink("nowhere", root.join("to-nothing")).unwrap();
            std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
            let removal = typed(&root, link, true, recursive, force);
            let what = format!("{link}/ recursive {recursive} force {force}");
            let found: Vec<_> = removal.failures.iter().map(|f| f.error.kind()).collect();
            let expected: Vec<_> = kind.into_iter().collect();
            assert_eq!(found, expected, "{what}");
            if let Some(failure) = removal.failures.first() {
                assert!(failure.relative_path.as_os_str().is_empty(), "{what}");
            }
            assert!(
                root.join(link).symlink_metadata().is_ok(),
                "{what}: the link stands"
            );
            assert!(root.join("a.txt").exists(), "{what}");
            if emptied {
                // `x.txt`, `sub/y.txt`, `sub/deep/z.txt`, `sub/deep`, `sub`.
                assert_eq!(removal.removed, 5, "{what}");
                assert!(root.join("dir").is_dir(), "{what}: the directory stands");
                assert_eq!(fs::read_dir(root.join("dir")).unwrap().count(), 0, "{what}");
            } else {
                assert_eq!(removal.removed, 0, "{what}");
                assert!(
                    root.join("dir/x.txt").exists() && root.join("dir/sub/deep/z.txt").exists(),
                    "{what}: nothing it points to is touched"
                );
            }
        }
        // The system's words for the link tried as a directory.
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink("dir", root.join("to-dir")).unwrap();
        let removal = typed(&root, "to-dir", true, true, false);
        assert_eq!(
            crate::disk_usage::os_reason(&removal.failures[0].error),
            "Not a directory"
        );
    }

    /// cr-r47-2: the links followed on the way to an operand and those
    /// followed at its last name, typed `link/`, are ONE count, as the
    /// system counts them for one path: one more than it follows — 25 on
    /// the way and 16 at the name, on Linux — is `Not a directory`, as
    /// `rm` says, `-f` saying nothing, and NOTHING is removed; the most it
    /// follows — 24 and 16 — is followed, and what it leads to emptied. The
    /// last name was followed with a count of its own, and the 41 links
    /// emptied the directory. The system command is the reference
    /// (`rm_follows_links_as_the_system_rm_does`).
    #[cfg(unix)]
    #[test]
    fn the_links_of_one_operand_are_counted_once() {
        let way = anchored::MOST_LINKS - 15;
        let build = || {
            let (tmp, root) = tree();
            fs::create_dir_all(root.join("far/target/sub")).unwrap();
            fs::write(root.join("far/target/kept.txt"), b"x").unwrap();
            fs::write(root.join("far/target/sub/deep.txt"), b"x").unwrap();
            std::os::unix::fs::symlink("far", root.join("w1")).unwrap();
            for i in 2..=way {
                std::os::unix::fs::symlink(format!("w{}", i - 1), root.join(format!("w{i}")))
                    .unwrap();
            }
            std::os::unix::fs::symlink("target", root.join("far/l1")).unwrap();
            for i in 2..=16 {
                std::os::unix::fs::symlink(format!("l{}", i - 1), root.join(format!("far/l{i}")))
                    .unwrap();
            }
            (tmp, root)
        };
        let past = format!("w{way}/l16");
        for force in [false, true] {
            let (_tmp, root) = build();
            let removal = typed(&root, &past, true, true, force);
            let what = format!("{past}/ -r, -f {force}");
            let expected: Vec<_> = (!force)
                .then_some((String::new(), std::io::ErrorKind::NotADirectory))
                .into_iter()
                .collect();
            assert_eq!(reasons(&removal), expected, "{what}");
            assert_eq!(removal.removed, 0, "{what}");
            assert!(
                root.join("far/target/kept.txt").exists()
                    && root.join("far/target/sub/deep.txt").exists(),
                "{what}: nothing it leads to is touched"
            );
        }
        let (_tmp, root) = build();
        let most = format!("w{}/l16", way - 1);
        let removal = typed(&root, &most, true, true, true);
        assert!(
            removal.failures.is_empty(),
            "{most}/: {:?}",
            removal.failures
        );
        // `kept.txt`, `sub/deep.txt` and `sub`.
        assert_eq!(removal.removed, 3, "{most}/");
        assert_eq!(fs::read_dir(root.join("far/target")).unwrap().count(), 0);
        assert!(root.join("far/l16").is_symlink());
    }

    /// D-2026-11-27-5: what `rm -r link/` meets inside the directory the
    /// link leads to is what `rm -r` meets in any tree. An entry that
    /// cannot be removed is told, and then the link is not tried — `rm`
    /// tells that one entry alone. A link in there goes as the link; one
    /// that leads to the directory holding the operand empties that too,
    /// and the operand is then not there.
    #[cfg(unix)]
    #[test]
    fn what_is_met_through_a_link_typed_as_a_directory_is_met_as_in_any_tree() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink("dir", root.join("to-dir")).unwrap();
        std::os::unix::fs::symlink("../a.txt", root.join("dir/sub/to-a")).unwrap();
        fs::create_dir_all(root.join("dir/locked")).unwrap();
        fs::write(root.join("dir/locked/held.txt"), b"x").unwrap();
        fs::set_permissions(root.join("dir/locked"), fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = fs::write(root.join("dir/locked/probe"), b"x").is_ok();
        let removal = typed(&root, "to-dir", true, true, false);
        fs::set_permissions(root.join("dir/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if !privileged {
            assert_eq!(
                reasons(&removal),
                [(
                    "locked/held.txt".to_string(),
                    std::io::ErrorKind::PermissionDenied
                )],
                "the one entry, and not the link"
            );
            assert!(root.join("dir/locked/held.txt").exists());
        }
        assert!(
            root.join("a.txt").exists(),
            "a link in there went as the link"
        );
        assert!(!root.join("dir/sub").exists() && root.join("to-dir").is_symlink());

        // A link to the directory that holds it: everything in it goes, the
        // link among it, and then the operand is not there.
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink(".", root.join("dir/sub/self")).unwrap();
        let removal = typed(&root, "dir/sub/self", true, true, false);
        assert_eq!(
            reasons(&removal),
            [(String::new(), std::io::ErrorKind::NotFound)]
        );
        assert_eq!(fs::read_dir(root.join("dir/sub")).unwrap().count(), 0);
        assert!(root.join("dir/x.txt").exists());
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink(".", root.join("dir/sub/self")).unwrap();
        let forced = typed(&root, "dir/sub/self", true, true, true);
        assert!(forced.failures.is_empty(), "{:?}", forced.failures);
    }

    /// AC-3 through a link: a link typed as a directory that leads to the
    /// ROOT itself — `.` at the top, `../..` from below, the root's
    /// absolute path, out by `..` and back in by the root's own name, or a
    /// chain to one of those — is the root, and is refused as the root is
    /// (`THE_ROOT_ITSELF`), `-r`, `-f`, both or neither, with NOTHING
    /// removed. It is told by which directory the link leads to. Typed
    /// plainly, such a link is an entry, and goes as the link.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_root_is_the_root_and_is_refused() {
        fn everything(root: &Path) -> Vec<PathBuf> {
            let mut all: Vec<PathBuf> = walkdir::WalkDir::new(root)
                .follow_links(false)
                .into_iter()
                .map(|entry| entry.unwrap().path().to_path_buf())
                .collect();
            all.sort();
            all
        }
        let build = || {
            let (tmp, root) = tree();
            std::os::unix::fs::symlink(".", root.join("up")).unwrap();
            std::os::unix::fs::symlink("../..", root.join("dir/sub/top")).unwrap();
            std::os::unix::fs::symlink(&root, root.join("abs")).unwrap();
            let back = Path::new("..").join(root.file_name().unwrap());
            std::os::unix::fs::symlink(back, root.join("back")).unwrap();
            std::os::unix::fs::symlink("up", root.join("chain")).unwrap();
            (tmp, root)
        };
        for link in ["up", "dir/sub/top", "abs", "back", "chain"] {
            for (recursive, force) in [(true, false), (true, true), (false, false), (false, true)] {
                let (_tmp, root) = build();
                let whole = everything(&root);
                let what = format!("{link}/ -r {recursive} -f {force}");
                let removal = typed(&root, link, true, recursive, force);
                assert_eq!(removal.removed, 0, "{what}");
                assert_eq!(removal.failures.len(), 1, "{what}: {:?}", removal.failures);
                let failure = &removal.failures[0];
                assert!(failure.relative_path.as_os_str().is_empty(), "{what}");
                assert!(is_the_root_itself(&failure.error), "{what}: {failure:?}");
                assert_eq!(
                    crate::disk_usage::os_reason(&failure.error),
                    THE_ROOT_ITSELF,
                    "{what}"
                );
                assert_eq!(everything(&root), whole, "{what}: nothing removed");
            }
        }
        // Typed plainly, it is a link like any other.
        let (_tmp, root) = build();
        let plain = typed(&root, "up", false, true, false);
        assert_eq!((plain.removed, plain.failures.len()), (1, 0));
        assert!(!root.join("up").is_symlink() && root.join("dir/x.txt").exists());
    }

    /// D-2026-11-27-5, and the module stays the boundary: a link is
    /// followed on the way to an operand and at an operand typed as a
    /// directory — relative or absolute, alone or in a chain — while what
    /// it leads to is in the root, and refused, `-f` or not, the moment it
    /// leads out: by its own text, by `..` above the root, or by a link it
    /// leads to. What is outside is never touched, nor even looked at — a
    /// link to a place that is not there is refused for leading out, not
    /// told that it is not there. A ring is the system's refusal.
    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_within_the_root_and_never_out_of_it() {
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = fs::canonicalize(outside_dir.path()).unwrap();
        let build = || {
            let (tmp, root) = tree();
            fs::create_dir_all(outside.join("victim/sub")).unwrap();
            fs::write(outside.join("victim/v.txt"), b"not yours").unwrap();
            fs::write(outside.join("victim/sub/w.txt"), b"not yours").unwrap();
            let link = |text: &Path, at: &str| std::os::unix::fs::symlink(text, root.join(at));
            link(&outside.join("victim"), "out-abs").unwrap();
            // Up out of the root by `..`, to `/`, and down elsewhere.
            let mut climb = PathBuf::new();
            for _ in root.components().skip(1) {
                climb.push("..");
            }
            link(
                &climb
                    .join(outside.strip_prefix("/").unwrap())
                    .join("victim"),
                "out-rel",
            )
            .unwrap();
            link(Path::new("out-abs"), "chain-out").unwrap();
            link(Path::new("/no/such/place/at/all"), "ghost").unwrap();
            // Inside: absolute, out by `..` and back in by the root's own
            // name, and a chain.
            link(&root.join("dir"), "abs-in").unwrap();
            let back_in = Path::new("..").join(root.file_name().unwrap()).join("dir");
            link(&back_in, "back-in").unwrap();
            link(Path::new("abs-in"), "chain-in").unwrap();
            link(Path::new("ring-b"), "ring-a").unwrap();
            link(Path::new("ring-a"), "ring-b").unwrap();
            (tmp, root)
        };
        let outside_whole = || {
            fs::read(outside.join("victim/v.txt")).unwrap() == b"not yours"
                && fs::read(outside.join("victim/sub/w.txt")).unwrap() == b"not yours"
        };
        // Out of the root: refused, as the operand's one failure.
        for (operand, as_directory) in [
            ("out-abs/v.txt", false),
            ("out-abs/sub", false),
            ("out-rel/v.txt", false),
            ("chain-out/v.txt", false),
            ("out-abs", true),
            ("out-rel", true),
            ("chain-out", true),
            ("ghost", true),
            ("ghost/x", false),
        ] {
            for (recursive, force) in [(true, false), (true, true), (false, false)] {
                let (_tmp, root) = build();
                let what =
                    format!("{operand} as directory {as_directory}, -r {recursive} -f {force}");
                let removal = typed(&root, operand, as_directory, recursive, force);
                assert_eq!(removal.removed, 0, "{what}");
                assert_eq!(removal.failures.len(), 1, "{what}: {:?}", removal.failures);
                assert!(
                    leads_out_of_the_root(&removal.failures[0].error),
                    "{what}: {:?}",
                    removal.failures
                );
                assert_eq!(
                    crate::disk_usage::os_reason(&removal.failures[0].error),
                    "the path leaves the module"
                );
                assert!(outside_whole(), "{what}: outside untouched");
                assert!(root.join(operand.split('/').next().unwrap()).is_symlink());
            }
        }
        // Typed plainly, a link that leads out is an entry of the root,
        // and goes as the link.
        let (_tmp, root) = build();
        let link = typed(&root, "out-abs", false, true, false);
        assert_eq!((link.removed, link.failures.len()), (1, 0));
        assert!(!root.join("out-abs").is_symlink() && outside_whole());

        // Inside the root: followed, on the way and at the operand.
        for (operand, as_directory, gone) in [
            ("abs-in/x.txt", false, "dir/x.txt"),
            ("back-in/x.txt", false, "dir/x.txt"),
            ("chain-in/sub", false, "dir/sub"),
            ("abs-in", true, "dir/sub"),
            ("back-in", true, "dir/sub"),
            ("chain-in", true, "dir/x.txt"),
        ] {
            let (_tmp, root) = build();
            let removal = typed(&root, operand, as_directory, true, true);
            assert!(
                removal.failures.is_empty(),
                "{operand}: {:?}",
                removal.failures
            );
            assert!(!root.join(gone).exists(), "{operand}: {gone} went");
            assert!(
                root.join("dir").is_dir() && root.join("a.txt").exists(),
                "{operand}"
            );
            assert!(outside_whole(), "{operand}");
        }
        // A ring on the way: the system's words for it.
        let (_tmp, root) = build();
        let ring = typed(&root, "ring-a/x", false, true, true);
        assert_eq!(ring.failures.len(), 1, "{:?}", ring.failures);
        assert_eq!(
            crate::disk_usage::os_reason(&ring.failures[0].error),
            "Too many levels of symbolic links"
        );
    }

    fn reasons(removal: &Removal) -> Vec<(String, std::io::ErrorKind)> {
        removal
            .failures
            .iter()
            .map(|failure| {
                (
                    failure.relative_path.to_string_lossy().replace('\\', "/"),
                    failure.error.kind(),
                )
            })
            .collect()
    }

    /// AC-3: a file goes; a directory without `-r` is refused with "Is a
    /// directory" and nothing in it is touched — an empty one too; with
    /// `-r` the whole tree goes and every entry is counted.
    #[test]
    fn a_directory_needs_recursive_and_a_file_does_not() {
        let (_tmp, root) = tree();
        let file = rm(&root, "a.txt", false, false);
        assert_eq!((file.removed, file.failures.len()), (1, 0));
        assert!(!root.join("a.txt").exists());

        for dir in ["dir", "empty"] {
            let refused = rm(&root, dir, false, false);
            assert_eq!(refused.removed, 0);
            assert_eq!(
                reasons(&refused),
                [(String::new(), std::io::ErrorKind::IsADirectory)],
                "{dir}"
            );
        }
        assert!(root.join("dir/sub/deep/z.txt").exists() && root.join("empty").exists());

        let tree = rm(&root, "dir", true, false);
        assert!(tree.failures.is_empty(), "{:?}", tree.failures);
        // Three files and three directories.
        assert_eq!(tree.removed, 6);
        assert!(!root.join("dir").exists());
    }

    /// AC-3: an operand that is not there is an error, in the system's own
    /// words, unless `-f`; and `-f` changes nothing else — a directory
    /// still needs `-r`.
    #[test]
    fn a_missing_operand_is_an_error_unless_forced() {
        let (_tmp, root) = tree();
        let missing = rm(&root, "nothing-here", false, false);
        assert_eq!(
            reasons(&missing),
            [(String::new(), std::io::ErrorKind::NotFound)]
        );
        assert_eq!(
            crate::disk_usage::os_reason(&missing.failures[0].error),
            if cfg!(windows) {
                "The system cannot find the file specified."
            } else {
                "No such file or directory"
            }
        );
        let forced = rm(&root, "nothing-here", false, true);
        assert_eq!((forced.removed, forced.failures.len()), (0, 0));
        let dir = rm(&root, "dir", false, true);
        assert_eq!(
            reasons(&dir),
            [(String::new(), std::io::ErrorKind::IsADirectory)]
        );
    }

    /// AC-12: a symbolic link is removed as the link it is, at the operand
    /// and inside a tree, and nothing it points to is touched.
    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_removed_and_never_followed() {
        let (_tmp, root) = tree();
        fs::create_dir_all(root.join("outside-target")).unwrap();
        fs::write(root.join("outside-target/kept.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("dir"), root.join("to-dir")).unwrap();
        std::os::unix::fs::symlink(root.join("outside-target"), root.join("dir/sub/to-outside"))
            .unwrap();

        // The link to a directory needs no `-r`: it is not a directory.
        let link = rm(&root, "to-dir", false, false);
        assert_eq!((link.removed, link.failures.len()), (1, 0));
        assert!(root.join("dir/x.txt").exists(), "its target is untouched");

        let tree = rm(&root, "dir", true, false);
        assert!(tree.failures.is_empty(), "{:?}", tree.failures);
        assert!(!root.join("dir").exists());
        assert!(
            root.join("outside-target/kept.txt").exists(),
            "a link inside the tree was removed, not followed"
        );
    }

    /// AC-12: an entry that cannot be removed is reported and the walk
    /// goes on — everything else goes, and each directory above the
    /// failure is left standing with no report of its own, as `rm -r`
    /// leaves it.
    #[cfg(unix)]
    #[test]
    fn a_removal_goes_on_past_an_entry_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = tree();
        fs::create_dir_all(root.join("dir/locked")).unwrap();
        fs::write(root.join("dir/locked/held.txt"), b"x").unwrap();
        fs::set_permissions(root.join("dir/locked"), fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = fs::write(root.join("dir/locked/probe"), b"x").is_ok();
        let _ = fs::remove_file(root.join("dir/locked/probe"));

        let removal = rm(&root, "dir", true, false);
        fs::set_permissions(root.join("dir/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("skipping: running privileged, mode 555 does not stop a removal");
            return;
        }
        assert_eq!(
            reasons(&removal),
            [(
                "locked/held.txt".to_string(),
                std::io::ErrorKind::PermissionDenied
            )],
            "the one entry, once — not the directories above it"
        );
        assert!(root.join("dir/locked/held.txt").exists());
        assert!(
            !root.join("dir/x.txt").exists() && !root.join("dir/sub").exists(),
            "everything else went"
        );
        // Three files and two directories (`sub`, `sub/deep`); `dir` and
        // `dir/locked` stand.
        assert_eq!(removal.removed, 5);
    }

    /// A target outside the root is that operand's failure — `-f` or not,
    /// by its own path or through a link that leaves — and nothing of it
    /// is touched (cr-uv1-3: it used to end the whole request, with what
    /// the operands before it had done unreported). A cancelled removal
    /// stops.
    #[test]
    fn a_target_outside_the_root_is_a_failure_of_that_operand() {
        let (_tmp, root) = tree();
        let outside = tempfile::tempdir().unwrap();
        let elsewhere = fs::canonicalize(outside.path()).unwrap();
        fs::write(elsewhere.join("victim.txt"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&elsewhere, root.join("way-out")).unwrap();
        let mut targets = vec![elsewhere.join("victim.txt")];
        if cfg!(unix) {
            targets.push(root.join("way-out/victim.txt"));
        }
        for target in targets {
            for force in [false, true] {
                let removal = remove_as_rm(
                    &target,
                    false,
                    Some(&root),
                    RmOptions {
                        recursive: true,
                        force,
                    },
                    None,
                )
                .expect("an answer about the operand");
                assert_eq!(removal.removed, 0, "{}", target.display());
                assert_eq!(
                    reasons(&removal),
                    [(String::new(), std::io::ErrorKind::PermissionDenied)],
                    "{}",
                    target.display()
                );
                assert_eq!(
                    crate::disk_usage::os_reason(&removal.failures[0].error),
                    "the path leaves the module"
                );
            }
        }
        assert!(elsewhere.join("victim.txt").exists());

        // Below a directory that cannot be searched: the system's own
        // words for it, as `rm` gives them, and still one operand's.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::create_dir_all(root.join("blocked")).unwrap();
            fs::write(root.join("blocked/entry"), b"x").unwrap();
            fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o000)).unwrap();
            let privileged = fs::read_dir(root.join("blocked")).is_ok();
            let removal = rm(&root, "blocked/entry", false, false);
            fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o755)).unwrap();
            if !privileged {
                assert_eq!(
                    reasons(&removal),
                    [(String::new(), std::io::ErrorKind::PermissionDenied)]
                );
                assert_eq!(
                    crate::disk_usage::os_reason(&removal.failures[0].error),
                    "Permission denied"
                );
                assert!(root.join("blocked/entry").exists());
            }
        }

        let abort = AtomicBool::new(true);
        let error = remove_as_rm(
            &root.join("dir"),
            false,
            Some(&root),
            RmOptions {
                recursive: true,
                force: false,
            },
            Some(&abort),
        )
        .unwrap_err();
        assert!(matches!(error, DeletionError::Cancelled { .. }), "{error}");
        assert!(root.join("dir/x.txt").exists());
    }

    /// cr-uv1-5: every entry that cannot be removed is told, however
    /// many — 1,001 here, where the list stopped at 1,000 and a flag said
    /// "more" — each as it is met, and the count of what went is exact.
    /// And a listener that has gone ends the removal where it is.
    #[cfg(unix)]
    #[test]
    fn every_entry_that_cannot_be_removed_is_told() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = tree();
        fs::create_dir_all(root.join("dir/many")).unwrap();
        for at in 0..1001 {
            fs::write(root.join(format!("dir/many/f{at:04}")), b"").unwrap();
        }
        fs::set_permissions(root.join("dir/many"), fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = fs::write(root.join("dir/many/probe"), b"x").is_ok();
        let _ = fs::remove_file(root.join("dir/many/probe"));
        let unlock = || {
            fs::set_permissions(root.join("dir/many"), fs::Permissions::from_mode(0o755)).unwrap()
        };
        if privileged {
            unlock();
            eprintln!("skipping: running privileged, mode 555 does not stop a removal");
            return;
        }
        let options = RmOptions {
            recursive: true,
            force: false,
        };

        // Told as it goes: the first failure is heard before the last
        // entry is met, and none is held back.
        let mut told = Vec::new();
        let removed = remove_as_rm_reporting(
            &root.join("dir"),
            false,
            Some(&root),
            options,
            None,
            &mut |failure| {
                told.push(failure.relative_path);
                Ok(())
            },
        )
        .expect("an answer");
        assert_eq!(told.len(), 1001, "each of them, and no flag in their place");
        told.sort();
        told.dedup();
        assert_eq!(told.len(), 1001, "each once");
        assert!(told.iter().all(|path| path.starts_with("many")));
        // Three files and two directories went; `dir` and `dir/many` stand.
        assert_eq!(removed, 5);

        // The listener goes after the third: the removal ends there.
        let mut heard = 0;
        let error = remove_as_rm_reporting(
            &root.join("dir"),
            false,
            Some(&root),
            options,
            None,
            &mut |_| {
                heard += 1;
                if heard == 3 {
                    Err(Stopped)
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error, DeletionError::Cancelled { .. }), "{error}");
        assert_eq!(heard, 3, "nothing is told to nobody");

        // And held whole, for a caller that wants it so.
        let whole = rm(&root, "dir", true, false);
        unlock();
        assert_eq!(whole.failures.len(), 1001);
    }

    /// cr-uv2-3: a removal that is called off stops — before its operand
    /// is touched, and between one entry and the next. It was asked only
    /// when an entry FAILED, so a removal that went well went on to the
    /// end for a listener that had gone.
    #[test]
    fn a_removal_called_off_stops_where_it_is() {
        let options = RmOptions {
            recursive: true,
            force: false,
        };
        let never_told = &mut |failure: RemovalFailure| -> Result<(), Stopped> {
            panic!("nothing fails here: {failure:?}")
        };

        // Before anything: a file, and a tree, are left whole.
        let (_tmp, root) = tree();
        for (operand, stays) in [("a.txt", "a.txt"), ("dir", "dir/x.txt")] {
            let error = remove_as_rm_reporting(
                &root.join(operand),
                false,
                Some(&root),
                options,
                Some(&|| true),
                never_told,
            )
            .unwrap_err();
            assert!(matches!(error, DeletionError::Cancelled { .. }), "{error}");
            assert!(root.join(stays).exists(), "{operand} was not touched");
        }

        // Part way: asked once for the operand and once for each entry,
        // and called off at the twentieth question.
        fs::create_dir_all(root.join("many")).unwrap();
        for at in 0..100 {
            fs::write(root.join(format!("many/f{at:03}")), b"").unwrap();
        }
        let asked = std::cell::Cell::new(0);
        let removed = remove_as_rm_reporting(
            &root.join("many"),
            false,
            Some(&root),
            options,
            Some(&|| {
                asked.set(asked.get() + 1);
                asked.get() >= 20
            }),
            never_told,
        );
        // Where every entry is asked about, eighteen went. ci-windows-rm-
        // call-off: elsewhere the tree is the standard library's to remove,
        // whole or not at all, and the question is put before it only — the
        // twentieth never comes, and the tree goes whole. Expected there to
        // stop untouched, the guard read a removal it could not call off.
        if cfg!(unix) {
            let error = removed.unwrap_err();
            assert!(matches!(error, DeletionError::Cancelled { .. }), "{error}");
            let left = fs::read_dir(root.join("many")).unwrap().count();
            assert_eq!(left, 82, "it stopped between two entries");
            // And one that is never called off is removed.
            let removed = remove_as_rm_reporting(
                &root.join("many"),
                false,
                Some(&root),
                options,
                Some(&|| false),
                never_told,
            )
            .expect("removed");
            assert_eq!(removed, left as u64 + 1);
            assert!(!root.join("many").exists());
        } else {
            assert_eq!(removed.ok(), Some(101), "removed whole");
            assert!(!root.join("many").exists());
        }
    }

    /// The versions an account would hold `names` below `tree` as: each
    /// as it stands.
    #[cfg(unix)]
    fn held_of(tree: &Path, names: &[&str]) -> Vec<Held> {
        use std::os::unix::fs::MetadataExt as _;
        names
            .iter()
            .map(|name| {
                let metadata = fs::symlink_metadata(tree.join(name)).unwrap();
                // As a walk reads it: the content of a file with several
                // names (cr-uv7-1).
                let content = (metadata.nlink() > 1).then(|| {
                    crate::moved::content_of(
                        &fs::File::open(tree.join(name)).unwrap(),
                        &crate::moved::Version::of(&metadata),
                    )
                    .unwrap()
                });
                (
                    PathBuf::from(name),
                    crate::moved::Version::of(&metadata),
                    content,
                )
            })
            .collect()
    }

    /// A file a move's account holds: its path, its version, and what it
    /// held where the walk read that.
    #[cfg(unix)]
    type Held = (PathBuf, crate::moved::Version, Option<[u8; 32]>);

    /// `operand` below `root`, removed as a move removes it when its
    /// account holds `held`: what stayed.
    #[cfg(unix)]
    fn removed_for_a_move(root: &Path, operand: &str, held: &[Held]) -> Vec<String> {
        let keep = |path: &Path, met: &Met| {
            // Every directory here is one the walk read.
            if met.kind == MetKind::Directory {
                return None;
            }
            let holds = met.kind == MetKind::File
                && held.iter().any(|(name, version, content)| {
                    name == path
                        && *version == met.version
                        && match met.content {
                            Content::NotAsked => true,
                            Content::Digest(digest) => *content == Some(digest),
                            Content::Unreadable => false,
                        }
                });
            (!holds).then(|| std::io::Error::other("not a file the move sent"))
        };
        let mut stayed = Vec::new();
        remove_what_may_go(
            &root.join(operand),
            false,
            Some(root),
            RmOptions {
                recursive: true,
                force: false,
            },
            None,
            Some(&keep),
            &mut |failure| {
                stayed.push(failure.relative_path.to_string_lossy().into_owned());
                Ok(())
            },
        )
        .unwrap();
        stayed
    }

    /// cr-uv10-2: what `find -delete` found is removed only where it was
    /// found and as it was. Its directory replaced by another holding
    /// another name for the same file: the entry stays. The entry replaced
    /// in its directory by another file: it stays. As it was: it goes.
    #[cfg(unix)]
    #[test]
    fn a_found_entry_is_removed_only_where_and_as_it_was_found() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let identity = |path: &Path| {
            let found = fs::symlink_metadata(path).unwrap();
            (found.dev(), found.ino())
        };
        let seen_at = |dir: &Path| Some((identity(dir), Some(identity(&dir.join("f"))), None));
        let mut remover = Remover::below(&root);

        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/f"), b"found").unwrap();
        let seen = seen_at(&root.join("d"));
        fs::rename(root.join("d"), root.join("d-was-here")).unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::hard_link(root.join("d-was-here/f"), root.join("d/f")).unwrap();
        assert!(remover
            .remove_found(&root.join("d/f"), false, seen)
            .is_err());
        assert!(root.join("d/f").exists(), "the directory was replaced");

        fs::create_dir_all(root.join("g")).unwrap();
        fs::write(root.join("g/f"), b"found").unwrap();
        let seen = seen_at(&root.join("g"));
        fs::write(root.join("g/another"), b"another").unwrap();
        fs::rename(root.join("g/another"), root.join("g/f")).unwrap();
        assert!(remover
            .remove_found(&root.join("g/f"), false, seen)
            .is_err());
        assert_eq!(
            fs::read(root.join("g/f")).unwrap(),
            b"another",
            "the entry was replaced"
        );

        let seen = seen_at(&root.join("g"));
        remover
            .remove_found(&root.join("g/f"), false, seen)
            .unwrap();
        assert!(!root.join("g/f").exists(), "as it was: gone");

        // cr-uv11-1: found by its kind alone — a link — and a file put at
        // its name since: it stays.
        fs::create_dir_all(root.join("k")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("k/l")).unwrap();
        let by_kind = Some((identity(&root.join("k")), None, Some(MetKind::Link)));
        fs::write(root.join("k/file"), b"a file").unwrap();
        fs::rename(root.join("k/file"), root.join("k/l")).unwrap();
        assert!(remover
            .remove_found(&root.join("k/l"), false, by_kind)
            .is_err());
        assert_eq!(
            fs::read(root.join("k/l")).unwrap(),
            b"a file",
            "a file is no link"
        );
    }

    /// cr-uv5-3: a file with several names goes by every one of them when
    /// the account holds them all. Taking the first name changes the file
    /// — the time it was last changed moves — and its other names were
    /// then refused as changed since they were read: a move of a file
    /// with two names delivered both and left one. The removal knows the
    /// change its own unlink made, and asks about each further name as
    /// the file stood before it — across directories, and name after
    /// name.
    #[cfg(unix)]
    #[test]
    fn a_file_with_several_names_goes_by_each_that_was_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = root.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("a"), b"one file").unwrap();
        fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
        fs::hard_link(tree.join("a"), tree.join("sub/c")).unwrap();
        fs::write(tree.join("alone"), b"another").unwrap();
        let held = held_of(&tree, &["a", "b", "sub/c", "alone"]);
        let stayed = removed_for_a_move(&root, "tree", &held);
        assert!(stayed.is_empty(), "{stayed:?}");
        assert!(!tree.exists());

        // A name that was NOT sent stays, and so does the file: the
        // names that were sent go.
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("a"), b"one file").unwrap();
        fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
        fs::hard_link(tree.join("a"), tree.join("kept")).unwrap();
        let held = held_of(&tree, &["a", "b"]);
        assert_eq!(removed_for_a_move(&root, "tree", &held), ["kept"]);
        assert_eq!(fs::read(tree.join("kept")).unwrap(), b"one file");
        assert!(!tree.join("a").exists() && !tree.join("b").exists());
    }

    /// cr-uv5-3: and only its OWN change. A file written to by anyone
    /// else after one of its names went is no longer the file the account
    /// holds, and its other name stays — as it would with one name.
    #[cfg(unix)]
    #[test]
    fn a_file_changed_after_one_of_its_names_went_keeps_the_other() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = root.join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("a"), b"one file").unwrap();
        fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
        let held = held_of(&tree, &["a", "b"]);
        let written = std::rc::Rc::new(std::cell::Cell::new(false));
        let stayed = {
            let (tree, written) = (tree.clone(), std::rc::Rc::clone(&written));
            let _hook = between_each(move |stage, path| {
                if stage == "removed" && !written.get() {
                    // The name that is left, whichever went first.
                    let left = if path == Path::new("a") { "b" } else { "a" };
                    let mut file = fs::OpenOptions::new()
                        .append(true)
                        .open(tree.join(left))
                        .unwrap();
                    file.write_all(b", and more").unwrap();
                    written.set(true);
                }
            });
            removed_for_a_move(&root, "tree", &held)
        };
        assert!(
            written.get(),
            "the file was written to between its two names"
        );
        assert_eq!(stayed.len(), 1, "{stayed:?}");
        assert_eq!(
            fs::read(tree.join(&stayed[0])).unwrap(),
            b"one file, and more"
        );
    }

    /// cr-uv6-1: a write that lands BETWEEN a removal's two looks at a
    /// file with several names — after the look that lets a name go,
    /// before the look that says how its unlink left the file — is not
    /// the removal's own change. It was recorded as one: the file as
    /// appended to became "how the removal left it", the next name passed
    /// as the file that was sent, and the last copy of the appended bytes
    /// went with it. The other name stays, with what was written.
    /// cr-uv7-1: and a rewrite between those two looks that a look cannot
    /// see — as many bytes, its time put back — is seen by what the file
    /// holds: the other name stays, with what was written. It went, as the
    /// file that was sent.
    #[cfg(unix)]
    #[test]
    fn a_rewrite_no_look_can_see_keeps_the_other_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = root.join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("a"), b"one file").unwrap();
        fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
        let held = held_of(&tree, &["a", "b"]);
        let written = std::rc::Rc::new(std::cell::Cell::new(false));
        let stayed = {
            let (tree, written) = (tree.clone(), std::rc::Rc::clone(&written));
            let _hook = between_each(move |stage, name| {
                if stage == "unlinking a name" && !written.get() {
                    let other = tree.join(if name == Path::new("a") { "b" } else { "a" });
                    let was = fs::metadata(&other).unwrap().modified().unwrap();
                    fs::write(&other, b"two file").unwrap();
                    std::fs::set_times(&other, std::fs::FileTimes::new().set_modified(was))
                        .unwrap();
                    written.set(true);
                }
            });
            removed_for_a_move(&root, "tree", &held)
        };
        assert!(
            written.get(),
            "the file was rewritten between the two looks"
        );
        assert_eq!(stayed.len(), 1, "{stayed:?}");
        assert_eq!(
            fs::read(tree.join(&stayed[0])).unwrap(),
            b"two file",
            "the only copy of what was written"
        );
    }

    /// cr-uv8-1: and what a later name holds is read from the file the
    /// removal found there, and no other. Another file put at the name
    /// before it is read — of the same bytes and time — is somebody
    /// else's, and stays, whole; the file written to once it is read — its
    /// first bytes, which the digest has, its time put back — stays, with
    /// what was written. Each went: the first as the file that was sent,
    /// the second with the bytes written since.
    #[cfg(unix)]
    #[test]
    fn a_later_names_content_is_read_from_the_file_seen() {
        use std::os::unix::fs::{FileExt as _, MetadataExt as _};
        use std::sync::{Arc, Mutex};
        struct Unhooked((u64, u64));
        impl Drop for Unhooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = crate::moved::WHILE_CONTENT_IS_READ_HOOKS.lock() {
                    hooks.retain(|(file, _)| *file != self.0);
                }
            }
        }
        let mtime_of = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        for swapped in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let tree = root.join("tree");
            fs::create_dir_all(&tree).unwrap();
            fs::write(tree.join("a"), b"one file").unwrap();
            fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
            let held = held_of(&tree, &["a", "b"]);
            // The later name, once the removal is about to read it.
            let later: Arc<Mutex<Option<PathBuf>>> = Arc::default();
            let changed = Arc::new(AtomicBool::new(false));
            let _unhooked = (!swapped).then(|| {
                let metadata = fs::metadata(tree.join("a")).unwrap();
                let file = (metadata.dev(), metadata.ino());
                let (later, changed) = (Arc::clone(&later), Arc::clone(&changed));
                crate::moved::WHILE_CONTENT_IS_READ_HOOKS
                    .lock()
                    .unwrap()
                    .push((
                        file,
                        Arc::new(move |stage, _| {
                            let at = later.lock().unwrap().clone();
                            if let (Some(at), "read") = (at, stage) {
                                if !changed.swap(true, Ordering::SeqCst) {
                                    let was = mtime_of(&at);
                                    let file =
                                        fs::OpenOptions::new().write(true).open(&at).unwrap();
                                    file.write_at(b"two", 0).unwrap();
                                    std::fs::set_times(
                                        &at,
                                        std::fs::FileTimes::new().set_modified(was),
                                    )
                                    .unwrap();
                                }
                            }
                        }),
                    ));
                Unhooked(file)
            });
            let stayed = {
                let (tree, later, changed) =
                    (tree.clone(), Arc::clone(&later), Arc::clone(&changed));
                let scratch = root.join("somebody else's");
                let _hook = between_each(move |stage, name| {
                    if stage != "reading what a file holds" {
                        return;
                    }
                    let at = tree.join(name);
                    *later.lock().unwrap() = Some(at.clone());
                    if swapped && !changed.swap(true, Ordering::SeqCst) {
                        fs::write(&scratch, b"one file").unwrap();
                        std::fs::set_times(
                            &scratch,
                            std::fs::FileTimes::new().set_modified(mtime_of(&at)),
                        )
                        .unwrap();
                        fs::rename(&scratch, &at).unwrap();
                    }
                });
                removed_for_a_move(&root, "tree", &held)
            };
            assert!(changed.load(Ordering::SeqCst), "swapped: {swapped}");
            assert_eq!(stayed.len(), 1, "swapped: {swapped}: {stayed:?}");
            assert_eq!(
                fs::read(tree.join(&stayed[0])).unwrap(),
                if swapped {
                    &b"one file"[..]
                } else {
                    &b"two file"[..]
                },
                "swapped: {swapped}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_between_a_removals_two_looks_keeps_the_other_name() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = root.join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("a"), b"one file").unwrap();
        fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
        let held = held_of(&tree, &["a", "b"]);
        let written = std::rc::Rc::new(std::cell::Cell::new(false));
        let stayed = {
            let (tree, written) = (tree.clone(), std::rc::Rc::clone(&written));
            let _hook = between_each(move |stage, name| {
                if stage == "unlinking a name" && !written.get() {
                    // By the name that is not going, whichever that is.
                    let other = if name == Path::new("a") { "b" } else { "a" };
                    let mut file = fs::OpenOptions::new()
                        .append(true)
                        .open(tree.join(other))
                        .unwrap();
                    file.write_all(b", and more").unwrap();
                    written.set(true);
                }
            });
            removed_for_a_move(&root, "tree", &held)
        };
        assert!(
            written.get(),
            "the file was written to between the two looks"
        );
        assert_eq!(stayed.len(), 1, "{stayed:?}");
        assert_eq!(
            fs::read(tree.join(&stayed[0])).unwrap(),
            b"one file, and more",
            "the only copy of what was written"
        );
    }

    /// cr-r50-2: a move's source put in a link's place after the removal
    /// looked at it and before it opened it is asked about as what stands
    /// there — told by the move's own reason — and nothing is removed
    /// through the link. It was the system's `Too many levels of symbolic
    /// links`, a reason no kind tells.
    #[cfg(unix)]
    #[test]
    fn a_source_swapped_for_a_link_before_it_is_opened_is_told_as_it_stands() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src, aside) = (root.join("src"), root.join("aside"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f"), b"read").unwrap();
        // As a move's removal answers for the source itself: a directory
        // may go on, anything else is another source.
        let keep = |path: &Path, met: &Met| {
            (path.as_os_str().is_empty() && met.kind != MetKind::Directory)
                .then(|| std::io::Error::from(crate::moved::Stays::Replaced))
        };
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        let mut failures = Vec::new();
        let removed = {
            let (from, to, done) = (src.clone(), aside.clone(), std::rc::Rc::clone(&swapped));
            let _hook = between_each(move |stage, _| {
                if stage == "opening the operand" && !done.get() {
                    fs::rename(&from, &to).unwrap();
                    std::os::unix::fs::symlink("aside", &from).unwrap();
                    done.set(true);
                }
            });
            remove_what_may_go(
                &src,
                false,
                Some(&root),
                RmOptions {
                    recursive: true,
                    force: true,
                },
                None,
                Some(&keep),
                &mut |failure| {
                    failures.push((
                        failure.relative_path,
                        crate::moved::Stays::of(&failure.error),
                    ));
                    Ok(())
                },
            )
            .unwrap()
        };
        assert!(swapped.get(), "swapped between the look and the open");
        assert_eq!(removed, 0);
        assert_eq!(
            failures,
            [(PathBuf::new(), Some(crate::moved::Stays::Replaced))]
        );
        assert_eq!(fs::read(aside.join("f")).unwrap(), b"read");
        assert!(fs::symlink_metadata(&src).unwrap().is_symlink());
    }

    /// What a test does between a check and the act it guards, on this
    /// thread, until the value returned is dropped.
    #[cfg(unix)]
    fn between_each(hook: impl FnMut(&'static str, &Path) + 'static) -> impl Drop {
        struct Cleared;
        impl Drop for Cleared {
            fn drop(&mut self) {
                BETWEEN.with(|between| between.borrow_mut().take());
            }
        }
        BETWEEN.with(|between| *between.borrow_mut() = Some(Box::new(hook)));
        Cleared
    }

    /// cr-uv1-2: a directory of the tree that is swapped for a link after
    /// it was listed is not gone into. The walk lists `dir`, finds `sub` a
    /// directory, and before it opens `sub` the directory is moved away
    /// and a link to another tree — with the same names in it — is put in
    /// its place. The removal that looked `dir/sub` up again by its path
    /// listed, and emptied, the other tree. `sub` is opened IN `dir` and
    /// never through a link: what stands there now is removed as the link
    /// it is, and the tree it points to is whole.
    /// TREE_FIDELITY D10 (slice 2): `mirror`'s planned removal of
    /// `sub/victim.txt`, after the plan and before the removal, meets `sub`
    /// exchanged for a link to another tree holding a `victim.txt` of its
    /// own. Removed by its name in its directory, reached from the root held
    /// and never through a link, nothing in the other tree is touched — and
    /// the planned file, moved aside with its directory, is not lost either.
    /// Checked by its whole path and then removed by that path again, the
    /// other tree's file was deleted.
    #[cfg(unix)]
    #[test]
    fn a_planned_removal_is_never_made_through_a_link_put_on_its_way() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dst.join("sub/victim.txt"), b"planned").unwrap();
        std::fs::write(outside.join("victim.txt"), b"keep").unwrap();
        let canonical = std::fs::canonicalize(&dst).unwrap();
        let (sub, saved, to) = (dst.join("sub"), dst.join("sub.saved"), outside.clone());
        let _seam = between_each(move |stage, _| {
            if stage == "removing a planned entry"
                && std::fs::symlink_metadata(&sub).is_ok_and(|found| found.is_dir())
            {
                std::fs::rename(&sub, &saved).unwrap();
                std::os::unix::fs::symlink(&to, &sub).unwrap();
            }
        });
        let result = execute_deletion_plan_beneath(
            &[dst.join("sub/victim.txt")],
            &[],
            &dst,
            DeletionOptions {
                operation: "mirror delete",
                canonical_root: Some(&canonical),
                abort: None,
                execute: true,
                directory_mode: DirectoryMode::EmptyOnly {
                    tolerate_nonempty: false,
                },
            },
            &mut |_, _| {},
        );
        assert!(
            std::fs::symlink_metadata(dst.join("sub")).is_ok_and(|sub| sub.is_symlink()),
            "the seam ran"
        );
        assert_eq!(
            std::fs::read(outside.join("victim.txt")).unwrap(),
            b"keep",
            "nothing is deleted through a link: {result:?}"
        );
        assert_eq!(
            std::fs::read(dst.join("sub.saved/victim.txt")).unwrap(),
            b"planned"
        );
        assert!(result.is_err(), "{result:?}");
    }

    /// The same plan with nothing in the way removes what it planned, and a
    /// directory left empty, each by its name in its directory.
    #[cfg(unix)]
    #[test]
    fn a_planned_removal_beneath_the_root_removes_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("sub/deeper")).unwrap();
        std::fs::write(dst.join("sub/deeper/a.txt"), b"a").unwrap();
        std::fs::write(dst.join("top.txt"), b"t").unwrap();
        std::os::unix::fs::symlink("/nonexistent", dst.join("sub/link")).unwrap();
        let canonical = std::fs::canonicalize(&dst).unwrap();
        let mut seen = Vec::new();
        let stats = execute_deletion_plan_beneath(
            &[
                dst.join("sub/deeper/a.txt"),
                dst.join("top.txt"),
                dst.join("sub/link"),
                dst.join("sub/gone.txt"),
            ],
            &[dst.join("sub/deeper"), dst.join("sub")],
            &dst,
            DeletionOptions {
                operation: "mirror delete",
                canonical_root: Some(&canonical),
                abort: None,
                execute: true,
                directory_mode: DirectoryMode::EmptyOnly {
                    tolerate_nonempty: false,
                },
            },
            &mut |path, is_dir| seen.push((path.to_path_buf(), is_dir)),
        )
        .unwrap();
        assert_eq!((stats.files, stats.dirs), (3, 2));
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[0], (dst.join("sub/deeper/a.txt"), false));
        assert!(!dst.join("sub").exists() && !dst.join("top.txt").exists());
        assert!(dst.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_link_mid_walk_is_not_followed() {
        let (_tmp, root) = tree();
        let elsewhere = tempfile::tempdir().unwrap();
        let other = fs::canonicalize(elsewhere.path()).unwrap();
        fs::create_dir_all(other.join("deep")).unwrap();
        for file in ["y.txt", "deep/z.txt"] {
            fs::write(other.join(file), b"not yours").unwrap();
        }
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        let _hook = {
            let (root, other, swapped) = (root.clone(), other.clone(), swapped.clone());
            between_each(move |stage, path| {
                if stage == "descending" && path == Path::new("sub") && !swapped.get() {
                    fs::rename(root.join("dir/sub"), root.join("moved-away")).unwrap();
                    std::os::unix::fs::symlink(&other, root.join("dir/sub")).unwrap();
                    swapped.set(true);
                }
            })
        };
        let removal = rm(&root, "dir", true, false);
        assert!(swapped.get(), "the swap happened while the walk ran");
        assert!(removal.failures.is_empty(), "{:?}", removal.failures);
        assert!(
            other.join("y.txt").exists() && other.join("deep/z.txt").exists(),
            "the tree the link points to is untouched"
        );
        assert!(!root.join("dir").exists(), "the operand went, link and all");
        // `x.txt`, the link, and `dir`.
        assert_eq!(removal.removed, 3);
        assert!(
            root.join("moved-away/deep/z.txt").exists(),
            "what was moved out of the operand is no part of it"
        );
    }

    /// cr-uv1-2, as D-2026-11-27-5 has it: the way to an operand is
    /// followed one name at a time from the root, each looked up IN the
    /// directory before it — never by a path checked once and opened
    /// later. While the removal walks to the operand `dir/sub/y.txt`, the
    /// moment before it looks at `dir`, `dir` is moved away and a link put
    /// in its place: to another tree outside the root, holding `sub/y.txt`
    /// too, the operand is refused for leading out and nothing is removed
    /// in either tree; to a tree inside the root, the link is followed as
    /// `rm` would follow it then, and that tree's file goes. A link put in
    /// below the operand once it is reached is met by the walk of the tree,
    /// which never enters one (`a_directory_swapped_for_a_link_mid_walk_is_not_followed`).
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_onto_the_way_to_an_operand_leads_nowhere_out() {
        for (force, out) in [(false, true), (true, true), (false, false)] {
            let (_tmp, root) = tree();
            let elsewhere = tempfile::tempdir().unwrap();
            let other = if out {
                fs::canonicalize(elsewhere.path()).unwrap()
            } else {
                root.join("inside")
            };
            fs::create_dir_all(other.join("sub")).unwrap();
            fs::write(other.join("sub/y.txt"), b"not yours").unwrap();
            let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
            let _hook = {
                let (root, other, swapped) = (root.clone(), other.clone(), swapped.clone());
                between_each(move |stage, path| {
                    if stage == "reaching" && path == Path::new("dir") && !swapped.get() {
                        fs::rename(root.join("dir"), root.join("moved-away")).unwrap();
                        std::os::unix::fs::symlink(&other, root.join("dir")).unwrap();
                        swapped.set(true);
                    }
                })
            };
            let removal = rm(&root, "dir/sub/y.txt", false, force);
            let what = format!("force {force}, out of the root {out}");
            assert!(swapped.get(), "{what}: the swap happened as the walk ran");
            assert!(root.join("moved-away/sub/y.txt").exists(), "{what}");
            if out {
                assert_eq!(removal.removed, 0, "{what}");
                assert_eq!(removal.failures.len(), 1, "{:?}", removal.failures);
                assert!(
                    removal.failures[0].relative_path.as_os_str().is_empty()
                        && leads_out_of_the_root(&removal.failures[0].error),
                    "{what}: {:?}",
                    removal.failures
                );
                assert_eq!(
                    fs::read(other.join("sub/y.txt")).unwrap(),
                    b"not yours",
                    "{what}: the other tree's file"
                );
            } else {
                assert!(
                    removal.failures.is_empty(),
                    "{what}: {:?}",
                    removal.failures
                );
                assert_eq!(removal.removed, 1, "{what}");
                assert!(
                    !other.join("sub/y.txt").exists(),
                    "{what}: followed, as rm would"
                );
            }
        }
    }

    /// cr-r47-1: the root a removal stays in is opened from `/` one name
    /// at a time and never through a link, and that one descriptor is the
    /// root for the whole walk. The root — or a directory above it —
    /// exchanged for a link to another directory with the same names in
    /// it, after the root was resolved: every removal is refused in words
    /// of its own ([`THE_ROOT_REPLACED`]), `-f` or not, by `rm`
    /// (`remove_as_rm`), by `find -delete`'s remover ([`Remover`]) and by
    /// its start ([`directory_beneath`]), and NOTHING in the other directory
    /// goes. It was opened by its path, through the link, and the other
    /// directory's entry removed. Exchanged while the walk to an operand
    /// runs — just before the walk meets a link with `..` in it, or an
    /// absolute one — the walk goes back up, or back to the root, from the
    /// root it holds: the entry that goes is the module's own, and the
    /// other directory is whole.
    #[cfg(unix)]
    #[test]
    fn the_root_is_held_as_it_was_found_and_never_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("above/m");
        let other = base.join("other/m");
        let fill = |at: &Path| {
            fs::create_dir_all(at.join("dir/sub")).unwrap();
            fs::write(at.join("dir/x.txt"), b"x").unwrap();
            fs::write(at.join("dir/sub/y.txt"), b"y").unwrap();
        };
        fill(&root);
        fill(&other);
        let other_whole = || {
            other.join("dir/x.txt").is_file()
                && other.join("dir/sub/y.txt").is_file()
                && other.join("dir/sub").is_dir()
        };
        let refused = |error: &std::io::Error, what: &str| {
            assert!(is_the_root_replaced(error), "{what}: {error:?}");
            assert_eq!(
                crate::disk_usage::os_reason(error),
                THE_ROOT_REPLACED,
                "{what}"
            );
        };
        // The root itself, and a directory above it, made a link.
        let swaps: [(PathBuf, PathBuf, PathBuf); 2] = [
            (root.clone(), base.join("above/m-was"), other.clone()),
            (
                base.join("above"),
                base.join("above-was"),
                base.join("other"),
            ),
        ];
        for (at, aside, to) in &swaps {
            fs::rename(at, aside).unwrap();
            std::os::unix::fs::symlink(to, at).unwrap();
            let what = format!("{} made a link", at.display());
            for (operand, as_directory, recursive, force) in [
                ("dir", false, true, false),
                ("dir", true, true, true),
                ("dir/x.txt", false, false, false),
                ("dir/sub", true, true, false),
                ("missing", false, false, true),
            ] {
                let what = format!("{what}: rm {operand} -r {recursive} -f {force}");
                let removal = typed(&root, operand, as_directory, recursive, force);
                assert_eq!(removal.removed, 0, "{what}");
                assert_eq!(removal.failures.len(), 1, "{what}: {:?}", removal.failures);
                refused(&removal.failures[0].error, &what);
                assert!(other_whole(), "{what}: the other directory");
            }
            let mut remover = Remover::below(&root);
            for (entry, directory) in [("dir/x.txt", false), ("dir/sub/y.txt", false)] {
                let error = remover
                    .remove(&root.join(entry), directory)
                    .expect_err("nothing through the link");
                refused(&error, &format!("{what}: find -delete of {entry}"));
            }
            refused(
                &directory_beneath(&root, Path::new("dir")).expect_err("its start"),
                &format!("{what}: find -delete's start"),
            );
            assert!(other_whole(), "{what}: the other directory");
            fs::remove_file(at).unwrap();
            fs::rename(aside, at).unwrap();
        }

        // Made a link while the walk to an operand runs, just before the
        // walk meets a link that leads back up, or one that names the root
        // by its absolute path.
        std::os::unix::fs::symlink("../dir", root.join("dir/hop")).unwrap();
        std::os::unix::fs::symlink(root.join("dir"), root.join("dir/abs")).unwrap();
        for (at, aside, to) in &swaps {
            for operand in ["dir/hop/x.txt", "dir/abs/x.txt"] {
                fs::write(root.join("dir/x.txt"), b"x").unwrap();
                let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
                let _hook = {
                    let (at, aside, to, swapped) =
                        (at.clone(), aside.clone(), to.clone(), swapped.clone());
                    let link = Path::new(operand).parent().unwrap().to_path_buf();
                    between_each(move |stage, path| {
                        if stage == "reaching" && path == link && !swapped.get() {
                            fs::rename(&at, &aside).unwrap();
                            std::os::unix::fs::symlink(&to, &at).unwrap();
                            swapped.set(true);
                        }
                    })
                };
                let removal = rm(&root, operand, false, false);
                let what = format!("{} made a link before {operand}", at.display());
                assert!(swapped.get(), "{what}: the swap happened as the walk ran");
                fs::remove_file(at).unwrap();
                fs::rename(aside, at).unwrap();
                assert!(
                    removal.failures.is_empty(),
                    "{what}: {:?}",
                    removal.failures
                );
                assert_eq!(removal.removed, 1, "{what}");
                assert!(!root.join("dir/x.txt").exists(), "{what}: the module's own");
                assert!(other_whole(), "{what}: the other directory");
            }
        }
    }

    /// cr-uv1-2: a directory that cannot be opened is one reported
    /// failure, and nothing in it is removed some other way — there is no
    /// removal by path to fall back on. Everything else goes.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_held_is_reported_and_left() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = tree();
        fs::create_dir_all(root.join("dir/sealed")).unwrap();
        fs::write(root.join("dir/sealed/held.txt"), b"x").unwrap();
        fs::set_permissions(root.join("dir/sealed"), fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = fs::read_dir(root.join("dir/sealed")).is_ok();

        let removal = rm(&root, "dir", true, false);
        fs::set_permissions(root.join("dir/sealed"), fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("skipping: running privileged, mode 000 does not stop a listing");
            return;
        }
        assert_eq!(
            reasons(&removal),
            [("sealed".to_string(), std::io::ErrorKind::PermissionDenied)]
        );
        assert!(root.join("dir/sealed/held.txt").exists());
        assert!(!root.join("dir/x.txt").exists() && !root.join("dir/sub").exists());
        // Three files and two directories; `dir` and `dir/sealed` stand.
        assert_eq!(removal.removed, 5);
    }

    /// cr-uv1-2: the listing is the held directory's own — every entry,
    /// `.` and `..` never among them, a directory told from a link to one.
    #[cfg(unix)]
    #[test]
    fn a_held_directory_lists_and_removes_its_own_entries() {
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink(root.join("dir"), root.join("to-dir")).unwrap();
        use anchored::ByName as _;
        let here = std::ffi::CString::new(".").unwrap();
        let mut held = anchored::Passage::open_root(&root)
            .unwrap()
            .open_child(&here)
            .unwrap();
        let mut listed = Vec::new();
        while let Some(entry) = held.next_entry() {
            let (name, is_dir) = entry.unwrap();
            let is_dir = match is_dir {
                Some(is_dir) => is_dir,
                None => held.is_directory(&name).unwrap(),
            };
            listed.push((name.to_string_lossy().into_owned(), is_dir));
        }
        listed.sort();
        assert_eq!(
            listed,
            [
                ("a.txt".to_string(), false),
                ("dir".to_string(), true),
                ("empty".to_string(), true),
                ("to-dir".to_string(), false),
            ]
        );
        assert!(held.next_entry().is_none(), "the end stays the end");
        // A link to a directory is not opened as one, and goes as a link.
        let link = std::ffi::CString::new("to-dir").unwrap();
        let refused = held
            .open_child(&link)
            .err()
            .expect("a link, not a directory");
        assert!(anchored::is_no_directory(&refused), "{refused}");
        held.remove(&link, false).unwrap();
        assert!(root.join("dir/x.txt").exists() && !root.join("to-dir").exists());
        // Outside the root is not reachable from it.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = fs::canonicalize(elsewhere.path()).unwrap();
        fs::write(outside.join("x"), b"x").unwrap();
        let refused = Remover::below(&root)
            .remove(&outside.join("x"), false)
            .expect_err("outside the root");
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(leads_out_of_the_root(&refused) && outside.join("x").exists());
    }

    /// cr-uv2-4: `rm` asks of a directory only what it needs of it. On the
    /// way to an operand that is to be SEARCHED: every such directory was
    /// opened to be read, and a file in a directory of mode 0300 — which
    /// `rm` removes — was `Permission denied`. And a directory that cannot
    /// be read is still removed when it is empty, as `rm` removes it.
    #[cfg(unix)]
    #[test]
    fn a_directory_is_asked_only_for_what_rm_needs_of_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = tree();
        let mode = |rel: &str, mode: u32| {
            fs::set_permissions(root.join(rel), fs::Permissions::from_mode(mode)).unwrap()
        };
        for dir in [
            "w/v/sub",
            "full/sub",
            "holds/sealed-empty",
            "blind",
            "searched",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "w/known",
            "w/v/known",
            "w/v/sub/file",
            "full/sub/inner",
            "holds/a",
            "searched/known",
        ] {
            fs::write(root.join(file), b"x").unwrap();
        }
        mode("w/v", 0o300);
        mode("w", 0o300);
        if fs::read_dir(root.join("w")).is_ok() {
            mode("w", 0o755);
            mode("w/v", 0o755);
            eprintln!("skipping: running privileged, no mode stops a listing");
            return;
        }

        // Write and search, no read, one level and two above the operand.
        assert!(reasons(&rm(&root, "w/known", false, false)).is_empty());
        assert!(reasons(&rm(&root, "w/v/known", false, false)).is_empty());
        let tree_below = rm(&root, "w/v/sub", true, false);
        assert!(reasons(&tree_below).is_empty());
        assert_eq!(tree_below.removed, 2);
        mode("w", 0o755);
        mode("w/v", 0o755);
        assert_eq!(fs::read_dir(root.join("w/v")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("w")).unwrap().count(), 1);

        // Search without write removes nothing, as ever.
        mode("searched", 0o100);
        let kept = rm(&root, "searched/known", false, false);
        mode("searched", 0o755);
        assert_eq!(
            reasons(&kept),
            [(String::new(), std::io::ErrorKind::PermissionDenied)]
        );
        assert!(root.join("searched/known").exists());

        // Not to be read, and empty: removed — as an operand, and below one.
        mode("blind", 0o000);
        let blind = rm(&root, "blind", true, false);
        assert!(reasons(&blind).is_empty() && blind.removed == 1);
        assert!(!root.join("blind").exists());
        mode("holds/sealed-empty", 0o000);
        let holds = rm(&root, "holds", true, false);
        assert!(reasons(&holds).is_empty(), "{:?}", reasons(&holds));
        assert_eq!(holds.removed, 3);
        assert!(!root.join("holds").exists());

        // Not to be read, and not empty: reported in those words, and left.
        mode("full/sub", 0o300);
        let full = rm(&root, "full", true, false);
        mode("full/sub", 0o755);
        assert_eq!(
            reasons(&full),
            [("sub".to_string(), std::io::ErrorKind::PermissionDenied)]
        );
        assert!(root.join("full/sub/inner").exists());
        assert_eq!(full.removed, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_only_counts_files_and_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).expect("nested dir");
        let file = nested.join("stale.txt");
        std::fs::write(&file, b"x").expect("fixture file");

        let stats = execute_deletion_plan(
            &[file],
            std::slice::from_ref(&nested),
            DeletionOptions {
                operation: "test delete",
                canonical_root: Some(&tmp.path().canonicalize().expect("canonical root")),
                abort: None,
                execute: true,
                directory_mode: DirectoryMode::EmptyOnly {
                    tolerate_nonempty: false,
                },
            },
        )
        .expect("delete plan");

        assert_eq!(stats, DeletionStats { files: 1, dirs: 1 });
        assert!(!nested.exists());
    }

    #[test]
    fn recursive_mode_removes_a_named_nonempty_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(tree.join("nested")).expect("tree");
        std::fs::write(tree.join("nested/file.txt"), b"x").expect("fixture file");

        let stats = execute_deletion_plan(
            &[],
            std::slice::from_ref(&tree),
            DeletionOptions {
                operation: "test purge",
                canonical_root: Some(&tmp.path().canonicalize().expect("canonical root")),
                abort: None,
                execute: true,
                directory_mode: DirectoryMode::Recursive,
            },
        )
        .expect("recursive purge");

        assert_eq!(stats, DeletionStats { files: 0, dirs: 1 });
        assert!(!tree.exists());
    }

    #[cfg(windows)]
    #[test]
    fn recursive_mode_clears_a_readonly_tree_before_purge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let nested = tree.join("nested");
        std::fs::create_dir_all(&nested).expect("tree");
        let file = nested.join("readonly.txt");
        std::fs::write(&file, b"x").expect("fixture file");
        for path in [&file, &nested, &tree] {
            let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).expect("set readonly");
        }

        let stats = execute_deletion_plan(
            &[],
            std::slice::from_ref(&tree),
            DeletionOptions {
                operation: "test purge",
                canonical_root: Some(&tmp.path().canonicalize().expect("canonical root")),
                abort: None,
                execute: true,
                directory_mode: DirectoryMode::Recursive,
            },
        )
        .expect("readonly recursive purge");

        assert_eq!(stats, DeletionStats { files: 0, dirs: 1 });
        assert!(!tree.exists());
    }

    #[test]
    fn abort_and_containment_are_checked_before_deletion() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("keep.txt");
        std::fs::write(&file, b"x").expect("fixture file");
        let abort = AtomicBool::new(true);
        let error = execute_deletion_plan(
            std::slice::from_ref(&file),
            &[],
            DeletionOptions {
                operation: "test delete",
                canonical_root: None,
                abort: Some(&abort),
                execute: true,
                directory_mode: DirectoryMode::EmptyOnly {
                    tolerate_nonempty: false,
                },
            },
        )
        .expect_err("abort must stop deletion");
        assert!(matches!(error, DeletionError::Cancelled { .. }));
        assert!(file.exists());

        abort.store(false, Ordering::Release);
        let elsewhere = tempfile::tempdir().expect("elsewhere");
        let error = execute_deletion_plan(
            std::slice::from_ref(&file),
            &[],
            DeletionOptions {
                operation: "test delete",
                canonical_root: Some(
                    &elsewhere
                        .path()
                        .canonicalize()
                        .expect("canonical elsewhere"),
                ),
                abort: Some(&abort),
                execute: true,
                directory_mode: DirectoryMode::EmptyOnly {
                    tolerate_nonempty: false,
                },
            },
        )
        .expect_err("containment must stop deletion");
        assert!(matches!(error, DeletionError::Containment { .. }));
        assert!(file.exists());
    }
}

#[cfg(all(test, unix))]
mod remover_tests {
    use super::*;
    use std::fs;

    /// Slice 4: `find -delete` removes an entry by its name in the
    /// directory that holds it — a file, a link as the link, a directory
    /// only when it is empty — and nothing through a link, or outside the
    /// root, or the root.
    #[test]
    fn an_entry_is_removed_by_its_name_where_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("root");
        fs::create_dir_all(root.join("d/full")).unwrap();
        fs::create_dir_all(root.join("d/empty")).unwrap();
        fs::write(root.join("d/full/f"), b"x").unwrap();
        fs::write(root.join("d/a"), b"x").unwrap();
        fs::write(root.join("d/b"), b"x").unwrap();
        fs::create_dir_all(root.join("elsewhere")).unwrap();
        fs::write(root.join("elsewhere/kept"), b"x").unwrap();
        std::os::unix::fs::symlink("elsewhere", root.join("d/link")).unwrap();
        let outside = root.parent().unwrap().join("outside");
        fs::write(&outside, b"x").unwrap();

        let mut remover = Remover::below(&root);
        // Two files of one directory, the directory reached once.
        remover.remove(&root.join("d/a"), false).unwrap();
        remover.remove(&root.join("d/b"), false).unwrap();
        assert!(!root.join("d/a").exists() && !root.join("d/b").exists());
        // An entry of ANOTHER directory goes from that one — and one of
        // its name in the directory reached before stays.
        fs::write(root.join("d/same"), b"x").unwrap();
        fs::write(root.join("elsewhere/same"), b"x").unwrap();
        remover.remove(&root.join("elsewhere/same"), false).unwrap();
        assert!(root.join("d/same").exists() && !root.join("elsewhere/same").exists());
        remover.remove(&root.join("d/same"), false).unwrap();
        // A link goes as the link; what it points to stays.
        remover.remove(&root.join("d/link"), false).unwrap();
        assert!(fs::symlink_metadata(root.join("d/link")).is_err());
        assert!(root.join("elsewhere/kept").exists());
        // A directory goes only when it is empty, and says why not.
        let full = remover.remove(&root.join("d/full"), true).unwrap_err();
        assert_eq!(full.kind(), std::io::ErrorKind::DirectoryNotEmpty);
        assert!(root.join("d/full/f").exists());
        remover.remove(&root.join("d/empty"), true).unwrap();
        assert!(!root.join("d/empty").exists());
        // A directory asked for as a file, and a file as a directory.
        assert!(remover.remove(&root.join("d/full"), false).is_err());
        assert!(remover.remove(&root.join("d/full/f"), true).is_err());
        assert!(root.join("d/full/f").exists());

        // Nothing outside the root, and not the root.
        assert!(remover.remove(&outside, false).is_err());
        assert!(remover.remove(&root, true).is_err());
        assert!(outside.exists() && root.exists());

        // A directory swapped for a link after it was listed: what was
        // in it is not reached through the link.
        fs::remove_file(root.join("d/full/f")).unwrap();
        fs::remove_dir(root.join("d/full")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", root.join("d/full")).unwrap();
        let mut remover = Remover::below(&root);
        assert!(remover.remove(&root.join("d/full/kept"), false).is_err());
        assert!(root.join("elsewhere/kept").exists());
    }
}
