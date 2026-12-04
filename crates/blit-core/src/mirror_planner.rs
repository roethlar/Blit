use eyre::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::checksum::{self, ChecksumType};
use crate::copy::file_needs_copy_with_checksum_type;
use crate::enumeration::{EntryKind, EnumeratedEntry, FileEnumerator};
use crate::fs_enum::{CopyJob, FileEntry, FileFilter};
use crate::manifest::{
    compare_file, needs_checksums, CompareMode, FileFacts, FileStatus, Uncomparable,
};

/// Planner responsible for deciding whether files should be transferred and for
/// computing mirror deletion plans.
#[derive(Clone, Copy, Debug)]
pub struct MirrorPlanner {
    checksum: Option<ChecksumType>,
}

/// Captures the remote file state used when comparing local enumerated entries
/// against remote metadata provided by the daemon.
#[derive(Clone, Debug)]
pub struct RemoteEntryState {
    pub size: u64,
    /// Signed whole seconds since 1970, the second the time falls in
    /// (`wire_metadata::unix_seconds`), as a manifest header carries it.
    pub mtime: i64,
    pub hash: Option<Vec<u8>>,
}

#[derive(Debug, Default, Clone)]
pub struct MirrorDeletionPlan {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    /// TREE_FIDELITY D8 (slice 5): the destination's links the plan does not
    /// delete — at a name the source has, or one shielded — each a way that
    /// may lead to what the run wrote or accepted through it ([`the_way`]).
    pub kept_links: Vec<PathBuf>,
}

/// TREE_FIDELITY D8 (slice 5): what [`the_way`] meets, looked at itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Met {
    Link,
    Directory,
    Other,
}

/// TREE_FIDELITY D8 (slice 5): every entry beneath a destination's root on
/// the way from the link at `start` (a name with no link above it) to where
/// it leads — each link met, each directory passed through, and what it ends
/// at — taken a name at a time: `look` says what stands at a name beneath
/// the root, itself (`None`: nothing, or no look); `read` what a link there
/// holds. A link's target is walked from the directory that holds it, an
/// absolute one from the root where it names a place beneath one of the
/// root's own names (`root_names`); a way that climbs above the root, leads
/// out of it, or goes round more than [`MAX_LINKS_ON_A_WAY`] links ends
/// there. Nothing is followed but by these looks: what is beneath the root
/// alone is on the way.
pub(crate) fn the_way(
    start: &Path,
    root_names: &[&Path],
    look: &mut dyn FnMut(&Path) -> Option<Met>,
    read: &mut dyn FnMut(&Path) -> Option<Vec<u8>>,
) -> Vec<PathBuf> {
    use std::collections::VecDeque;
    use std::path::Component;
    let mut way = Vec::new();
    let mut ahead: VecDeque<std::ffi::OsString> = VecDeque::new();
    let push_front = |ahead: &mut VecDeque<std::ffi::OsString>, path: &Path| {
        let names: Vec<std::ffi::OsString> = path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect();
        for name in names.into_iter().rev() {
            ahead.push_front(name);
        }
    };
    push_front(&mut ahead, start);
    let mut here = PathBuf::new();
    let mut links = 0usize;
    while let Some(name) = ahead.pop_front() {
        if name == ".." {
            if !here.pop() {
                break;
            }
            continue;
        }
        let at = here.join(&name);
        match look(&at) {
            Some(Met::Link) => {
                way.push(at.clone());
                links += 1;
                let Some(target) = read(&at).filter(|_| links <= MAX_LINKS_ON_A_WAY) else {
                    break;
                };
                // ci-win-absolute-link-way: a target with a root is read by
                // the rule of the system that holds the link — on Windows a
                // root of the link's own volume (`\dst`), a drive's (`C:\`, or
                // `C:/`) or a verbatim one (`\\?\C:\`) alike.
                match rooted(&target, cfg!(windows)) {
                    Rooted::Relative => {
                        let target = crate::raw_name::path_from_received_raw(&target, true)
                            .unwrap_or_else(|| {
                                PathBuf::from(String::from_utf8_lossy(&target).as_ref())
                            });
                        push_front(&mut ahead, &target);
                    }
                    Rooted::Root { .. } => {
                        let Some(beneath) = beneath_a_root(&target, root_names, cfg!(windows))
                        else {
                            break;
                        };
                        here = PathBuf::new();
                        for name in beneath.into_iter().rev() {
                            ahead.push_front(name_of(name));
                        }
                    }
                    Rooted::Unknown => break,
                }
            }
            Some(Met::Directory) => {
                way.push(at.clone());
                here = at;
            }
            Some(Met::Other) => {
                way.push(at);
                break;
            }
            None => break,
        }
    }
    way
}

/// The most links [`the_way`] goes through — the system's own bound.
pub(crate) const MAX_LINKS_ON_A_WAY: usize = 40;

/// ci-win-absolute-link-way: a path a link holds, read as the system that
/// holds the link reads it ([`rooted`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rooted<'a> {
    /// No root: read from the directory that holds the link.
    Relative,
    /// From a root: of `volume` (Windows: `C:`, or `\\server\share`, folded
    /// to one spelling), or — `None` — of the volume it is read on, by
    /// `names` (empty names and `.` set aside).
    Root {
        volume: Option<String>,
        names: Vec<&'a [u8]>,
    },
    /// Neither, as far as this reads it: a drive with no root after it
    /// (`C:dst`, the drive's own current directory), a device.
    Unknown,
}

/// ci-win-absolute-link-way: how `path` — a link's target, or a root's name,
/// as bytes (Unix: its own; Windows: its text) — is read. Unix: rooted when
/// it begins with `/`. `windows`: `\` and `/` both separate; `C:\`, `\\?\C:\`
/// and `\\.\C:\` are the root of drive `C:`; `\\server\share\` and
/// `\\?\UNC\server\share\` of that share; `\dst` the root of the volume it
/// is read on; `C:dst` and other device paths are [`Rooted::Unknown`].
pub(crate) fn rooted(path: &[u8], windows: bool) -> Rooted<'_> {
    fn is_separator(byte: u8, windows: bool) -> bool {
        byte == b'/' || (windows && byte == b'\\')
    }
    fn names(rest: &[u8], windows: bool) -> Vec<&[u8]> {
        rest.split(|&byte| is_separator(byte, windows))
            .filter(|name| !name.is_empty() && *name != b".")
            .collect()
    }
    /// A drive (`C:`) and what follows it: its root, or nothing — `None`
    /// for no drive.
    fn drive(at: &[u8], windows: bool) -> Option<Rooted<'_>> {
        let [letter, b':', rest @ ..] = at else {
            return None;
        };
        if !letter.is_ascii_alphabetic() {
            return None;
        }
        Some(match rest.first() {
            None => Rooted::Root {
                volume: Some(format!("{}:", letter.to_ascii_uppercase() as char)),
                names: Vec::new(),
            },
            Some(&byte) if is_separator(byte, windows) => Rooted::Root {
                volume: Some(format!("{}:", letter.to_ascii_uppercase() as char)),
                names: names(rest, windows),
            },
            Some(_) => Rooted::Unknown,
        })
    }
    /// `server\share` and what follows it.
    fn share(rest: &[u8], windows: bool) -> Rooted<'_> {
        let mut parts = rest.split(|&byte| is_separator(byte, windows));
        match (parts.next(), parts.next()) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => {
                let volume = format!(
                    r"\\{}\{}",
                    String::from_utf8_lossy(server),
                    String::from_utf8_lossy(share)
                );
                let skipped = server.len() + 1 + share.len();
                Rooted::Root {
                    volume: Some(volume.to_lowercase()),
                    names: names(&rest[skipped..], windows),
                }
            }
            _ => Rooted::Unknown,
        }
    }
    let separator = |byte: &u8| is_separator(*byte, windows);
    if !windows {
        return match path.first() {
            Some(b'/') => Rooted::Root {
                volume: None,
                names: names(path, false),
            },
            _ => Rooted::Relative,
        };
    }
    match path {
        // `\\?\` (verbatim) and `\\.\` (the device namespace).
        [first, second, b'?' | b'.', fourth, rest @ ..]
            if separator(first) && separator(second) && separator(fourth) =>
        {
            match (drive(rest, windows), rest) {
                (Some(rooted), _) => rooted,
                (None, [b'U' | b'u', b'N' | b'n', b'C' | b'c', after, at @ ..])
                    if separator(after) =>
                {
                    share(at, windows)
                }
                (None, _) => Rooted::Unknown,
            }
        }
        // `\\server\share`.
        [first, second, rest @ ..] if separator(first) && separator(second) => share(rest, windows),
        // `\dst`: the root of the volume it is read on.
        [first, ..] if separator(first) => Rooted::Root {
            volume: None,
            names: names(path, windows),
        },
        _ => drive(path, windows).unwrap_or(Rooted::Relative),
    }
}

/// ci-win-absolute-link-way: the names beneath one of `roots` (a root's
/// names, as bytes) that the rooted `target` names — a root of no volume
/// (Windows `\dst`) is the link's own, which is the root's; names compare
/// as the system compares them (Windows: without case). `None`: it names
/// no place beneath any of them.
pub(crate) fn beneath_a_root<'a>(
    target: &'a [u8],
    roots: &[&Path],
    windows: bool,
) -> Option<Vec<&'a [u8]>> {
    let Rooted::Root { volume, names } = rooted(target, windows) else {
        return None;
    };
    let same = |a: &[u8], b: &[u8]| {
        if windows {
            String::from_utf8_lossy(a).to_lowercase() == String::from_utf8_lossy(b).to_lowercase()
        } else {
            a == b
        }
    };
    roots.iter().find_map(|root| {
        let Rooted::Root {
            volume: root_volume,
            names: root_names,
        } = rooted(root.as_os_str().as_encoded_bytes(), windows)
        else {
            return None;
        };
        let one_volume = match (&volume, &root_volume) {
            (Some(target), Some(root)) => target == root,
            _ => true,
        };
        (one_volume
            && root_names.len() <= names.len()
            && root_names
                .iter()
                .zip(&names)
                .all(|(root, name)| same(root, name)))
        .then(|| names[root_names.len()..].to_vec())
    })
}

/// A name of a link's target, as the system names an entry: Unix, its
/// bytes; elsewhere its text (a target is read as text there).
fn name_of(name: &[u8]) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::OsStr::from_bytes(name).to_os_string()
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(name).into_owned().into()
    }
}

/// A manifest entry whose name is not valid UTF-8 (contract v7): the
/// lossy text every map is keyed by, and the exact source bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawNamedEntry {
    pub text: String,
    pub raw: Vec<u8>,
}

// Case-sensitivity is a property of the platform's default filesystem, and
// this key exists to model it so a mirror never deletes a file the source
// kept under a different case. Windows (NTFS) and macOS (APFS) are
// case-insensitive by default → fold (posix-normalize + Unicode lowercase);
// Linux (ext4/xfs) is case-sensitive → exact. This matters most for the
// unified session, the first mirror path that diffs a WIRE source set (the
// source's on-disk case) against the DEST filesystem: on a case-insensitive
// dest the two cases can diverge, and an exact key would delete the
// just-written file (review otp-6b F1). Case-insensitive Linux mounts and
// case-sensitive macOS volumes are rare misconfigurations a compile-time cfg
// cannot detect. af-3: the fold is Unicode lowercase (`Übung`/`übung`), and
// what a filesystem pairs beyond that — APFS NFC with NFD, `ς` with `σ`,
// `ß` with `SS`; NTFS both sigmas — is asked of the filesystem itself in
// `pair_unmatched_by_identity`, never approximated by a text rule.
#[cfg(any(windows, target_os = "macos"))]
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
struct CasefoldKey(String);

#[cfg(any(windows, target_os = "macos"))]
impl CasefoldKey {
    fn new(path: &Path) -> Self {
        let normalized = crate::path_posix::relative_path_to_posix(path).to_lowercase();
        CasefoldKey(normalized)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
struct CasefoldKey(PathBuf);

#[cfg(not(any(windows, target_os = "macos")))]
impl CasefoldKey {
    fn new(path: &Path) -> Self {
        CasefoldKey(path.to_path_buf())
    }
}

impl MirrorPlanner {
    pub fn new(enable_checksum: bool) -> Self {
        Self {
            checksum: if enable_checksum {
                Some(ChecksumType::Blake3)
            } else {
                None
            },
        }
    }

    pub fn plan_local_deletions_from_entries(
        &self,
        source_entries: &[EnumeratedEntry],
        destination: &Path,
        filter: &FileFilter,
    ) -> Result<MirrorDeletionPlan> {
        let enumerator = FileEnumerator::new(filter.clone_without_cache());
        let dest_entries = enumerator.enumerate_local(destination)?;

        let source_set = source_entries
            .iter()
            .map(|e| CasefoldKey::new(&e.relative_path))
            .collect::<HashSet<_>>();
        let mut dest_set = dest_entries
            .into_iter()
            .map(|e| (e.relative_path, matches!(e.kind, EntryKind::Directory)))
            .collect::<Vec<_>>();
        only_listed_directories(&mut dest_set, filter);

        Ok(plan_from_sets(
            destination,
            source_set,
            HashSet::new(),
            dest_set,
        ))
    }

    pub fn checksum_enabled(&self) -> bool {
        self.checksum.is_some()
    }

    fn should_copy(&self, src: &Path, dest: &Path) -> Result<bool, Uncomparable> {
        if !dest.exists() {
            return Ok(true);
        }
        match file_needs_copy_with_checksum_type(src, dest, self.checksum) {
            Ok(copies) => Ok(copies),
            // cr-r50-4: a pair the one comparison cannot compare, by the
            // kind it gave — never copied over.
            Err(error) => match error.downcast_ref::<Uncomparable>() {
                Some(kind) => Err(*kind),
                None => Ok(true),
            },
        }
    }

    /// Whether the source file of `job` is to be copied over its
    /// counterpart below `dest_root` — the one comparison's answer.
    /// cr-r50-4: `Err` where it cannot compare the two (a time it needs
    /// could not be read): that entry's failure, not a copy.
    pub fn should_copy_entry(
        &self,
        job: &CopyJob,
        src_root: &Path,
        dest_root: &Path,
    ) -> Result<bool, Uncomparable> {
        if job.entry.is_directory {
            return Ok(true);
        }
        let rel = job
            .entry
            .path
            .strip_prefix(src_root)
            .unwrap_or(job.entry.path.as_path());
        let dest = dest_root.join(rel);
        self.should_copy(&job.entry.path, &dest)
    }

    pub fn plan_local_deletions(
        &self,
        source: &Path,
        destination: &Path,
        filter: &FileFilter,
    ) -> Result<MirrorDeletionPlan> {
        let enumerator = FileEnumerator::new(filter.clone_without_cache());
        let source_entries = enumerator.enumerate_local(source)?;
        let dest_entries = enumerator.enumerate_local(destination)?;

        let source_set = source_entries
            .iter()
            .map(|e| CasefoldKey::new(&e.relative_path))
            .collect::<HashSet<_>>();
        let mut dest_set = dest_entries
            .into_iter()
            .map(|e| (e.relative_path, matches!(e.kind, EntryKind::Directory)))
            .collect::<Vec<_>>();
        only_listed_directories(&mut dest_set, filter);

        Ok(plan_from_sets(
            destination,
            source_set,
            HashSet::new(),
            dest_set,
        ))
    }

    pub fn plan_remote_deletions(
        &self,
        source_entries: &[EnumeratedEntry],
        dest_root: &Path,
        remote_entries: &[FileEntry],
    ) -> MirrorDeletionPlan {
        let source_set = source_entries
            .iter()
            .map(|e| CasefoldKey::new(&e.relative_path))
            .collect::<HashSet<_>>();

        let dest_set = remote_entries
            .iter()
            .map(|entry| {
                let rel = entry
                    .path
                    .strip_prefix(dest_root)
                    .unwrap_or(entry.path.as_path())
                    .to_path_buf();
                (rel, entry.is_directory)
            })
            .collect::<Vec<_>>();

        plan_from_sets(dest_root, source_set, HashSet::new(), dest_set)
    }
    pub fn plan_expected_deletions(
        &self,
        dest_root: &Path,
        expected: &std::collections::HashSet<PathBuf>,
    ) -> Result<MirrorDeletionPlan> {
        let enumerator = FileEnumerator::new(FileFilter::default());
        let dest_entries = enumerator.enumerate_local(dest_root)?;

        let mut source_keys = HashSet::new();
        for entry in &dest_entries {
            if expected.contains(&entry.absolute_path) {
                source_keys.insert(CasefoldKey::new(&entry.relative_path));
            }
        }

        let dest_set = dest_entries
            .into_iter()
            .map(|e| (e.relative_path, matches!(e.kind, EntryKind::Directory)))
            .collect::<Vec<_>>();

        Ok(plan_from_sets(
            dest_root,
            source_keys,
            HashSet::new(),
            dest_set,
        ))
    }

    /// otp-6: the unified session's single mirror-delete rule. Given the
    /// COMPLETE set of source-side relative file paths (posix, exactly as
    /// they arrived on the wire) and the enumeration `filter`, enumerate
    /// `dest_root` and return the extraneous entries — dest paths absent
    /// from the source set — dirs deepest-first.
    ///
    /// The session manifest lists files only (directories are implicit, see
    /// `spawn_manifest_task`), so a directory's survival is derived here from
    /// the parent chains of the kept files: a dir is extraneous iff no kept
    /// source file lives under it. This is the same derivation the daemon's
    /// `plan_extraneous_entries` does; centralizing it here is the session's
    /// "one delete rule" that replaces the three per-direction purges at
    /// cutover.
    ///
    /// `filter` scopes the dest enumeration: for `MirrorMode::FilteredSubset`
    /// it is the user's filter (so out-of-scope dest entries are never
    /// candidates); for `MirrorMode::All` it is `FileFilter::default()` (the
    /// whole dest tree is in scope).
    ///
    /// `shielded` (cr-ssc1-1, SOURCE_SIDE_CONTAINMENT A19) is the exact set
    /// of source paths that FAILED to land in this session: each one and
    /// every component-wise descendant of it at the destination is left
    /// alone — a skipped source *file* whose destination is a populated
    /// *directory* must not have that directory's contents deleted when
    /// the replacement never arrived. Unrelated extraneous entries are
    /// still deleted.
    /// `source_files` holds the text names of the REPRESENTABLE source
    /// entries; every raw-named entry comes through `raw_entries` and is
    /// kept under exactly one identity (cr-ssc5-5).
    /// cr-r50-1: every directory above a shielded path is kept as well — a
    /// failed file's parent, which the source may hold nothing else in, is
    /// not extraneous.
    pub fn plan_session_deletions(
        &self,
        dest_root: &Path,
        source_files: &HashSet<String>,
        raw_entries: &[RawNamedEntry],
        shielded: &HashSet<String>,
        raw_names_storable: bool,
        filter: &FileFilter,
    ) -> Result<MirrorDeletionPlan> {
        self.plan_session_deletions_shielding(
            dest_root,
            source_files,
            raw_entries,
            shielded,
            &[],
            raw_names_storable,
            filter,
            None,
        )
    }

    /// cr-r50-1: [`Self::plan_session_deletions`], with the failed entries
    /// known by their exact bytes besides (`shielded_raw`): each shields the
    /// one destination entry those bytes name — decoded where this host can
    /// store them, by its text where it cannot — with every directory above
    /// it. Such an entry need be on no manifest: one whose time could not be
    /// read is on none, and its text names another entry, or nothing.
    ///
    /// TREE_FIDELITY D10 (slice 2): with `held`, the destination's root as
    /// the pass holds it ([`crate::deletion::the_root_held_to_plan`]), the
    /// plan is made of THAT directory: it is walked beneath the descriptor
    /// held, and each identity the pairing asks for is read beneath it by
    /// name — never from `dest_root`'s path, which names what it names now.
    /// Without one, from the path, as before.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_session_deletions_shielding(
        &self,
        dest_root: &Path,
        source_files: &HashSet<String>,
        raw_entries: &[RawNamedEntry],
        shielded: &HashSet<String>,
        shielded_raw: &[RawNamedEntry],
        raw_names_storable: bool,
        filter: &FileFilter,
        held: Option<&crate::rooted::SourceRoot>,
    ) -> Result<MirrorDeletionPlan> {
        #[cfg(unix)]
        if let Some(held) = held {
            let mut looks = crate::rooted::LooksBeneath::of(held);
            return self.plan_session_deletions_with_probe(
                dest_root,
                source_files,
                raw_entries,
                shielded,
                shielded_raw,
                raw_names_storable,
                filter,
                Some(held),
                &mut |path| looks.identity(path.strip_prefix(dest_root).ok()?),
            );
        }
        self.plan_session_deletions_with_probe(
            dest_root,
            source_files,
            raw_entries,
            shielded,
            shielded_raw,
            raw_names_storable,
            filter,
            held,
            &mut |path| {
                crate::transfers::filter::entry_identity(path).map(|(identity, _)| identity)
            },
        )
    }

    /// `plan_session_deletions` with the destination filesystem's identity
    /// lookup (`pair_unmatched_by_identity`'s `probe`) injected, so tests
    /// count the probes and model a filesystem's pairing on any platform.
    #[allow(clippy::too_many_arguments)]
    fn plan_session_deletions_with_probe<F>(
        &self,
        dest_root: &Path,
        source_files: &HashSet<String>,
        raw_entries: &[RawNamedEntry],
        shielded: &HashSet<String>,
        shielded_raw: &[RawNamedEntry],
        raw_names_storable: bool,
        filter: &FileFilter,
        held: Option<&crate::rooted::SourceRoot>,
        probe: &mut F,
    ) -> Result<MirrorDeletionPlan>
    where
        F: FnMut(&Path) -> Option<(u64, u64)>,
    {
        // TREE_FIDELITY D10 (slice 2): beneath the root held, where there is
        // one — on Unix by descriptor in any case (`crate::enumeration`).
        // D10 (slice 5): the destination's links are entries of the walk —
        // never followed, never entered — each removed as itself where the
        // source has nothing at its name, and each kept a way to what the
        // run wrote or accepted through it (D8). Where links are carried to
        // (D12: Linux, for now); elsewhere a destination's links are passed
        // over, as before.
        let enumerator = FileEnumerator::new(filter.clone_without_cache())
            .carrying_links(cfg!(target_os = "linux"));
        let mut dest_entries = Vec::new();
        enumerator.walk(dest_root, held, |entry, _| {
            dest_entries.push(entry);
            Ok(())
        })?;

        // Kept set = every source file plus each of its ancestor dirs, so a
        // directory holding a kept file is itself kept (never deleted).
        // `kept_paths` records each path as the source spells it, for the
        // identity pairing below.
        let mut source_set: HashSet<CasefoldKey> = HashSet::new();
        let mut kept_paths: Vec<PathBuf> = Vec::new();
        let mut keep = |path: &Path| {
            keep_with_ancestors(&mut source_set, path, |kept| {
                kept_paths.push(kept.to_path_buf())
            });
        };
        for rel in source_files {
            keep(Path::new(rel));
        }
        // Contract v7 (D-F): a source name that is not valid UTF-8 lives at
        // the destination under ONE physical identity (cr-ssc5-5): its
        // exact bytes where this host can store them, its lossy text
        // otherwise. cr-ssc5-3: received bytes are decoded only where
        // storable. The text of a raw-named entry is kept on a storable
        // host only when a representable source entry has that very name
        // (`source_files` holds representable names only) — otherwise a
        // distinct file under the lossy text is extraneous.
        for entry in raw_entries {
            match crate::raw_name::path_from_received_raw(&entry.raw, raw_names_storable) {
                Some(path) => keep(&path),
                None => keep(Path::new(&entry.text)),
            }
        }

        // TREE_FIDELITY D8 (slice 5): the destination's links, each a way
        // that may lead to what the run wrote or accepted through it.
        let dest_links: Vec<PathBuf> = dest_entries
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Symlink { .. } | EntryKind::Link { .. }))
            .map(|e| e.relative_path.clone())
            .collect();
        let mut dest_set = dest_entries
            .into_iter()
            .map(|e| (e.relative_path, matches!(e.kind, EntryKind::Directory)))
            .collect::<Vec<_>>();
        let walked: HashSet<PathBuf> = if filter.is_empty() {
            HashSet::new()
        } else {
            dest_set.iter().map(|(rel, _)| rel.clone()).collect()
        };
        only_listed_directories(&mut dest_set, filter);
        // cr-ssc5-4: a failed entry shields its destination subtree under the
        // identity it actually has here — a raw-named entry's exact bytes
        // where storable (its text names nothing of its own there), its text
        // otherwise.
        // cr-fix2-3: a failed entry is known here by its TEXT only, and
        // several distinct raw names can collapse to one text (the
        // duplicate-collision case). Shield conservatively: EVERY raw entry
        // that collapses to it, decoded where storable — never a
        // first-match guess between them.
        // cr-fix3-1: and the text path itself only where it is a real
        // identity of the failure — always where raw names are unstorable
        // (the text is then the raw entry's identity), and on a storable
        // host only when no raw entry claims the text or a representable
        // source entry carries that very name. Otherwise the text names a
        // distinct, unrelated destination path (see the keep set above),
        // and shielding it would pin stale data forever.
        let mut shield_set: HashSet<CasefoldKey> = HashSet::new();
        let mut shield_paths: Vec<PathBuf> = Vec::new();
        let mut add_shield = |path: &Path| {
            if shield_set.insert(CasefoldKey::new(path)) {
                shield_paths.push(path.to_path_buf());
            }
        };
        for rel in shielded {
            let mut claimed_by_raw = false;
            for entry in raw_entries.iter().filter(|entry| &entry.text == rel) {
                claimed_by_raw = true;
                if let Some(path) =
                    crate::raw_name::path_from_received_raw(&entry.raw, raw_names_storable)
                {
                    add_shield(&path);
                }
            }
            if !raw_names_storable || !claimed_by_raw || source_files.contains(rel) {
                add_shield(Path::new(rel));
            }
        }
        // cr-r50-1: a failed entry known by its exact bytes is shielded by
        // them alone — the one destination entry they name. Its text is no
        // identity of it where the bytes can be stored (a name that is not
        // UTF-8 was shielded by its lossy text, and its own destination file
        // was deleted).
        for entry in shielded_raw {
            match crate::raw_name::path_from_received_raw(&entry.raw, raw_names_storable) {
                Some(path) => add_shield(&path),
                None => add_shield(Path::new(&entry.text)),
            }
        }
        // cr-r50-1: and every directory above a shielded path is kept. A
        // failed entry need be on no manifest (one whose time could not be
        // read is on none), so nothing kept its parent: the parent was
        // planned as extraneous — not empty, its removal failed and ended
        // the mirror, or counted as removed in a dry run.
        for path in &shield_paths {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                keep_with_ancestors(&mut source_set, parent, |kept| {
                    kept_paths.push(kept.to_path_buf())
                });
            }
        }

        pair_unmatched_by_identity(
            dest_root,
            &mut source_set,
            &mut shield_set,
            &kept_paths,
            &shield_paths,
            &dest_set,
            probe,
        );

        let mut plan = plan_from_sets(dest_root, source_set, shield_set, dest_set);
        if !filter.is_empty() {
            keep_dirs_holding_left_out_entries(&mut plan.dirs, dest_root, &walked, filter, held);
        }
        if !dest_links.is_empty() {
            let deleted: HashSet<&Path> = plan.files.iter().map(PathBuf::as_path).collect();
            let kept_links: Vec<PathBuf> = dest_links
                .into_iter()
                .map(|rel| dest_root.join(rel))
                .filter(|abs| !deleted.contains(abs.as_path()))
                .collect();
            plan.kept_links = kept_links;
        }
        Ok(plan)
    }

    /// The comparison this planner makes: `--checksum`'s, or the default.
    fn compare_mode(&self) -> CompareMode {
        match self.checksum {
            Some(ChecksumType::Blake3) => CompareMode::Checksum,
            _ => CompareMode::Default,
        }
    }

    /// Whether a local source entry is to be pushed over the remote file
    /// described by `remote_state` — the one comparison's answer
    /// ([`compare_file`], TRANSFER_RULINGS T1), the local hash read only
    /// when it would be read. A local hash that cannot be computed shows
    /// nothing equal: copied. cr-r50-4: `Err` where the comparison cannot
    /// compare the two (a time it needs could not be read): that entry's
    /// failure, not a copy.
    pub fn should_copy_remote_entry(
        &self,
        entry: &EnumeratedEntry,
        remote_state: Option<&RemoteEntryState>,
    ) -> Result<bool, Uncomparable> {
        match &entry.kind {
            EntryKind::Directory => Ok(false),
            EntryKind::Symlink { .. } | EntryKind::Link { .. } => Ok(remote_state.is_none()),
            EntryKind::File { size } => {
                let Some(remote) = remote_state else {
                    return Ok(true);
                };
                let source = FileFacts {
                    size: *size,
                    ..FileFacts::of_entry(&entry.metadata)
                };
                let mode = self.compare_mode();
                let local_hash = if needs_checksums(source.size, remote.size, mode) {
                    checksum::hash_file(&entry.absolute_path, ChecksumType::Blake3)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok(
                    compare_file(&source.with_checksum(&local_hash), &remote.facts(), mode)?
                        != FileStatus::Unchanged,
                )
            }
        }
    }

    /// Whether the remote file described by `remote_state` is to be pulled
    /// over what stands at `dest_path` — the one comparison's answer, as
    /// [`Self::should_copy_remote_entry`].
    pub fn should_fetch_remote_file(
        &self,
        dest_path: &Path,
        remote_state: &RemoteEntryState,
    ) -> Result<bool, Uncomparable> {
        // Nothing there, or no file there: fetched (cr-ecm12-3's rule).
        let Some(metadata) = dest_path.metadata().ok().filter(std::fs::Metadata::is_file) else {
            return Ok(true);
        };
        let target = FileFacts::of_file(dest_path, &metadata);
        let mode = self.compare_mode();
        let local_hash = if needs_checksums(remote_state.size, target.size, mode) {
            checksum::hash_file(dest_path, ChecksumType::Blake3).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(compare_file(
            &remote_state.facts(),
            &target.with_checksum(&local_hash),
            mode,
        )? != FileStatus::Unchanged)
    }
}

impl RemoteEntryState {
    /// What the comparison knows of the remote file: its size, its time
    /// (signed whole seconds, as the wire carries it) and its hash, where
    /// the daemon sent one.
    fn facts(&self) -> FileFacts<'_> {
        FileFacts {
            size: self.size,
            mtime_seconds: Some(self.mtime),
            checksum: self.hash.as_deref().unwrap_or_default(),
        }
    }
}

/// cr-ecm5-5: under a list of exact names (`--files-from`), the scope of a
/// mirror's deletions is the names listed — so a destination directory the
/// list does not name is no candidate, whatever it holds or lacks.
///
/// The walk admits EVERY directory under such a list, because a listed
/// file may lie anywhere below it (`FileFilter::should_include_dir`), and
/// each directory walked used to be a candidate: empty ones the source no
/// longer vouched for were removed. With a list that named nothing, a
/// daemon removed two empty directories nobody listed, and a local mirror
/// removed one that both sides held. A file was never affected — the
/// filter passes only listed files — and a directory the list does name
/// is a candidate like any listed entry.
fn only_listed_directories(dest_set: &mut Vec<(PathBuf, bool)>, filter: &FileFilter) {
    if let Some(listed) = filter.files_from.as_ref() {
        dest_set.retain(|(rel, is_dir)| !*is_dir || listed.contains(rel));
    }
}

fn plan_from_sets(
    dest_root: &Path,
    source_set: HashSet<CasefoldKey>,
    shield_set: HashSet<CasefoldKey>,
    dest_entries: Vec<(PathBuf, bool)>,
) -> MirrorDeletionPlan {
    let mut files = Vec::new();
    let mut dirs = Vec::new();

    for (rel, is_dir) in dest_entries {
        if rel.as_os_str().is_empty() {
            continue;
        }
        if source_set.contains(&CasefoldKey::new(&rel)) {
            continue;
        }
        // cr-ssc1-1: the entry, or any ancestor of it, is a path that
        // failed to land this session — shielded, whatever it holds.
        if !shield_set.is_empty() && is_shielded(&rel, &shield_set) {
            continue;
        }
        let abs = dest_root.join(&rel);
        if is_dir {
            dirs.push(abs);
        } else {
            files.push(abs);
        }
    }

    dirs.sort_by_key(|p| p.components().count());
    dirs.reverse();

    MirrorDeletionPlan {
        files,
        dirs,
        kept_links: Vec::new(),
    }
}

/// cr-g3fix5-1: drop from `dirs` (a deletion plan's directories, under
/// `dest_root`) every directory that holds an entry `filter` — the
/// deletion scope — leaves out, and every directory above one: an
/// excluded entry, in any spelling the destination pairs with it, is never
/// removed, so neither is the directory it lives in, whether or not the
/// source still has that directory. The source walk prunes an excluded
/// entry, so a source directory that held only excluded entries sends no
/// file and its destination counterpart is planned as extraneous (the
/// session manifest lists files only); the walk of the destination prunes
/// the excluded entry too, so the plan never saw it. Before, such a
/// directory was planned and survived only because removing it failed
/// with "not empty" (tolerated), while a dry run counted it as deleted;
/// with the destination's own spelling out of scope as well
/// (cr-g3fix5-1), the plan must not count on that. A child the walk
/// visited is in the plan or in the source, and a child the filter lets
/// through but the walk does not list (a symlink) leaves the directory
/// as it was. One listing per planned directory, never per entry.
fn keep_dirs_holding_left_out_entries(
    dirs: &mut Vec<PathBuf>,
    dest_root: &Path,
    walked: &HashSet<PathBuf>,
    filter: &FileFilter,
    held: Option<&crate::rooted::SourceRoot>,
) {
    #[cfg(unix)]
    let mut looks = held.map(crate::rooted::LooksBeneath::of);
    #[cfg(not(unix))]
    let _ = held;
    let mut kept: HashSet<PathBuf> = HashSet::new();
    for dir in dirs.iter() {
        if kept.contains(dir) {
            continue;
        }
        // TREE_FIDELITY D10 (slice 2): beneath the root held, where the pass
        // holds one.
        #[cfg(unix)]
        if let (Some(held), Some(looks)) = (held, looks.as_mut()) {
            let Ok(rel) = dir.strip_prefix(dest_root) else {
                continue;
            };
            if holds_left_out_beneath(held, looks, rel, dir, walked, filter) {
                keep_with_parents(&mut kept, dir, dest_root);
            }
            continue;
        }
        let (Ok(rel), Ok(listing)) = (dir.strip_prefix(dest_root), std::fs::read_dir(dir)) else {
            continue;
        };
        let holds = listing.flatten().any(|entry| {
            let child = rel.join(entry.file_name());
            if walked.contains(&child) {
                return false;
            }
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                return !filter.allows_dir(&child, &path);
            }
            std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                !filter.allows_entry(
                    Some(&child),
                    &path,
                    metadata.len(),
                    metadata.modified().ok(),
                )
            })
        });
        if holds {
            keep_with_parents(&mut kept, dir, dest_root);
        }
    }
    dirs.retain(|dir| !kept.contains(dir));
}

/// `dir` and each directory above it, up to `dest_root`, kept.
fn keep_with_parents(kept: &mut HashSet<PathBuf>, dir: &Path, dest_root: &Path) {
    let mut current = Some(dir);
    while let Some(path) = current {
        if path == dest_root || !path.starts_with(dest_root) {
            break;
        }
        if !kept.insert(path.to_path_buf()) {
            break;
        }
        current = path.parent();
    }
}

/// TREE_FIDELITY D10 (slice 2): whether the planned directory `rel` beneath
/// the root `held` holds an entry the walk did not list and the filter
/// leaves out — its listing read in the directory reached by name from the
/// root held, each entry looked at by its name there, never through a link:
/// what [`keep_dirs_holding_left_out_entries`] asks by path, of the
/// directory the deletions are made in. `dir` is its path, for the filter.
#[cfg(unix)]
fn holds_left_out_beneath(
    held: &crate::rooted::SourceRoot,
    looks: &mut crate::rooted::LooksBeneath<&crate::rooted::SourceRoot>,
    rel: &Path,
    dir: &Path,
    walked: &HashSet<PathBuf>,
    filter: &FileFilter,
) -> bool {
    let Ok(listing) = held.list_beneath(rel) else {
        return false;
    };
    listing.into_iter().any(|(name, kind)| {
        let child = rel.join(&name);
        if walked.contains(&child) {
            return false;
        }
        let path = dir.join(&name);
        let mut looked = || looks.look(&child).ok();
        let is_dir = match kind {
            Some(kind) => kind == crate::listing::Kind::Directory,
            None => looked().is_some_and(|found| found.is_dir()),
        };
        if is_dir {
            return !filter.allows_dir(&child, &path);
        }
        looked().is_some_and(|found| {
            !filter.allows_entry(Some(&child), &path, found.len(), found.modified().ok())
        })
    })
}

/// Insert `path` and each of its non-empty ancestors into `set`, calling
/// `on_new` for every key that was not there before.
fn keep_with_ancestors(set: &mut HashSet<CasefoldKey>, path: &Path, mut on_new: impl FnMut(&Path)) {
    if set.insert(CasefoldKey::new(path)) {
        on_new(path);
    }
    let mut current = path.parent();
    while let Some(parent) = current {
        if parent.as_os_str().is_empty() {
            break;
        }
        if set.insert(CasefoldKey::new(parent)) {
            on_new(parent);
        }
        current = parent.parent();
    }
}

/// af-3: pair, through the destination filesystem itself, the destination
/// entries no key matched with the kept and shielded paths no destination
/// key matched. `CasefoldKey` folds what Unicode lowercase folds; a
/// filesystem may pair more (APFS: NFC with NFD, `ς` with `σ`, `ß` with
/// `SS`; NTFS: both sigmas), and a mirror trusting the key alone would
/// delete the destination's spelling of a file the source kept, or of a
/// file that failed to land. `probe` is the identity of the entry a path
/// names (`entry_identity`, the link itself and never its target), `None`
/// when it names nothing. No text rule reproduces every filesystem's
/// table, so none is attempted.
///
/// FAST: probes are confined to candidate directories — a directory
/// holding, at one depth, both an unmatched destination entry and an
/// unmatched kept or shielded path, at least one of them spelled with a
/// non-ASCII byte (two ASCII paths pair only by case, which the key
/// already folds where the platform does). A pure-ASCII tree, a synced tree and an empty
/// destination (a first sync, dry run or not) probe nothing; within a
/// candidate directory the destination side is probed only once a source
/// path there resolved. Depth by depth, top down: a destination directory
/// paired with a kept directory aliases its children's grouping to the
/// kept directory's, so `bSS/a.txt` meets `bß/a.txt`.
///
/// A destination entry whose identity is a kept path's is kept with its
/// ancestors; one whose identity is a shielded path's is shielded with
/// its descendants. A hard link to a kept file counts as kept — the safe
/// direction, as `listed_name`'s over-exclusion is.
fn pair_unmatched_by_identity<F>(
    dest_root: &Path,
    source_set: &mut HashSet<CasefoldKey>,
    shield_set: &mut HashSet<CasefoldKey>,
    kept_paths: &[PathBuf],
    shield_paths: &[PathBuf],
    dest_entries: &[(PathBuf, bool)],
    probe: &mut F,
) where
    F: FnMut(&Path) -> Option<(u64, u64)>,
{
    let depth = |path: &Path| path.components().count();
    let dest_keys: HashSet<CasefoldKey> = dest_entries
        .iter()
        .map(|(rel, _)| CasefoldKey::new(rel))
        .collect();
    // Unmatched kept (`false`) and shielded (`true`) paths, bucketed by depth.
    let mut src_by_depth: Vec<Vec<(&Path, bool)>> = Vec::new();
    let unmatched_src = kept_paths
        .iter()
        .map(|path| (path.as_path(), false))
        .chain(shield_paths.iter().map(|path| (path.as_path(), true)))
        .filter(|(path, _)| {
            !path.as_os_str().is_empty() && !dest_keys.contains(&CasefoldKey::new(path))
        });
    for (path, is_shield) in unmatched_src {
        let level = depth(path);
        if src_by_depth.len() <= level {
            src_by_depth.resize_with(level + 1, Vec::new);
        }
        src_by_depth[level].push((path, is_shield));
    }
    if src_by_depth.iter().all(Vec::is_empty) {
        return;
    }
    // Unmatched destination entries (deletion candidates), bucketed by depth.
    let mut dest_by_depth: Vec<Vec<(&Path, bool)>> = vec![Vec::new(); src_by_depth.len()];
    for (rel, is_dir) in dest_entries {
        let level = depth(rel);
        if rel.as_os_str().is_empty()
            || level >= dest_by_depth.len()
            || source_set.contains(&CasefoldKey::new(rel))
            || (!shield_set.is_empty() && is_shielded(rel, shield_set))
        {
            continue;
        }
        dest_by_depth[level].push((rel.as_path(), *is_dir));
    }

    let parent_key = |path: &Path| CasefoldKey::new(path.parent().unwrap_or(Path::new("")));
    // The whole relative path, not the name alone: a child of a paired
    // directory (`bSS/a.txt` for `bß/a.txt`) has an ASCII name of its own.
    let non_ascii = |path: &Path| !path.as_os_str().as_encoded_bytes().is_ascii();
    #[derive(Default)]
    struct Group<'a> {
        src: Vec<(&'a Path, bool)>,
        dest: Vec<(&'a Path, bool)>,
        non_ascii: bool,
    }
    // A paired destination directory's key → its kept directory's key, so
    // the children of the one are grouped with the children of the other.
    let mut alias: HashMap<CasefoldKey, CasefoldKey> = HashMap::new();
    for (src_level, dest_level) in src_by_depth.iter().zip(&dest_by_depth) {
        if src_level.is_empty() || dest_level.is_empty() {
            continue;
        }
        let mut groups: HashMap<CasefoldKey, Group> = HashMap::new();
        for &(path, is_shield) in src_level {
            let group = groups.entry(parent_key(path)).or_default();
            group.non_ascii |= non_ascii(path);
            group.src.push((path, is_shield));
        }
        for &(rel, is_dir) in dest_level {
            let key = parent_key(rel);
            let key = alias.get(&key).cloned().unwrap_or(key);
            let Some(group) = groups.get_mut(&key) else {
                continue;
            };
            group.non_ascii |= non_ascii(rel);
            group.dest.push((rel, is_dir));
        }
        for group in groups.into_values() {
            if group.dest.is_empty() || !group.non_ascii {
                continue;
            }
            let mut kept: HashMap<(u64, u64), &Path> = HashMap::new();
            let mut shielded: HashSet<(u64, u64)> = HashSet::new();
            for (path, is_shield) in group.src {
                let Some(identity) = probe(&dest_root.join(path)) else {
                    continue;
                };
                if is_shield {
                    shielded.insert(identity);
                } else {
                    kept.entry(identity).or_insert(path);
                }
            }
            if kept.is_empty() && shielded.is_empty() {
                continue;
            }
            for (rel, is_dir) in group.dest {
                let Some(identity) = probe(&dest_root.join(rel)) else {
                    continue;
                };
                if shielded.contains(&identity) {
                    shield_set.insert(CasefoldKey::new(rel));
                }
                if let Some(paired) = kept.get(&identity) {
                    keep_with_ancestors(source_set, rel, |_| {});
                    if is_dir {
                        alias.insert(CasefoldKey::new(rel), CasefoldKey::new(paired));
                    }
                }
            }
        }
    }
}

/// Whether `rel` or any of its ancestors is in `shield_set`.
fn is_shielded(rel: &Path, shield_set: &HashSet<CasefoldKey>) -> bool {
    let mut current = Some(rel);
    while let Some(path) = current {
        // cr-fix1-1: test the path BEFORE stopping at the empty ancestor —
        // the empty relative path is a real identity (a single-file source
        // root), and a failed single-file mirror shields the whole
        // destination directory beneath it.
        if shield_set.contains(&CasefoldKey::new(path)) {
            return true;
        }
        if path.as_os_str().is_empty() {
            break;
        }
        current = path.parent();
    }
    false
}

#[cfg(test)]
mod comparison_tests {
    use super::*;

    /// cr-r50-4: the public planner's comparisons give the one comparison's
    /// answer for a destination of the source's size whose time cannot be
    /// read — it cannot be compared — where they said "copy".
    #[test]
    fn a_destination_whose_time_cannot_be_read_is_not_compared() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src_root, dest_root) = (root.join("src"), root.join("dest"));
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dest_root).unwrap();
        let (src, dest) = (src_root.join("f.txt"), dest_root.join("f.txt"));
        std::fs::write(&src, b"source").unwrap();
        std::fs::write(&dest, b"theirs").unwrap();
        let src_meta = std::fs::metadata(&src).unwrap();
        let _unread = crate::wire_metadata::time_unreadable_at(dest.clone());
        let planner = MirrorPlanner::new(false);
        let job = CopyJob {
            entry: FileEntry {
                path: src.clone(),
                size: src_meta.len(),
                is_directory: false,
            },
        };
        assert_eq!(
            planner.should_copy_entry(&job, &src_root, &dest_root),
            Err(Uncomparable::DestinationTimeUnread)
        );
        let remote = RemoteEntryState {
            size: src_meta.len(),
            mtime: crate::wire_metadata::mtime_seconds(&src_meta).unwrap(),
            hash: None,
        };
        assert_eq!(
            planner.should_fetch_remote_file(&dest, &remote),
            Err(Uncomparable::DestinationTimeUnread)
        );
        // `--checksum` reads no time: the bytes differ, copied.
        let hashing = MirrorPlanner::new(true);
        assert_eq!(
            hashing.should_copy_entry(&job, &src_root, &dest_root),
            Ok(true)
        );
    }
}

#[cfg(test)]
mod shield_tests {
    use super::*;
    use std::collections::HashSet;

    /// cr-ssc5-3: foreign raw bytes (a Linux name reaching a Windows or
    /// macOS destination) are never decoded during mirror planning on a
    /// host that cannot store them — the entry counts by its text only,
    /// the plan is computed, and an unrelated extraneous entry is still
    /// planned.
    /// cr-ssc5-4: a failed raw-named entry shields the destination subtree
    /// under its RAW path (where storable): a populated directory there is
    /// untouched, while an unrelated extraneous entry is still planned.
    #[test]
    fn a_failed_raw_named_entry_shields_its_raw_destination_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("realdir")).unwrap();
        std::fs::write(dst.join("realdir/child.bin"), b"keep me").unwrap();
        std::fs::write(dst.join("extraneous.bin"), b"x").unwrap();
        let raw = vec![RawNamedEntry {
            text: "caf\u{fffd}dir".to_string(),
            raw: b"realdir".to_vec(),
        }];
        let shielded: HashSet<String> = HashSet::from(["caf\u{fffd}dir".to_string()]);
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &shielded, true, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("extraneous.bin")],
            "the failed raw entry's subtree is untouched, the unrelated entry is planned: {plan:?}"
        );
        assert!(plan.dirs.is_empty(), "{plan:?}");
    }

    /// cr-fix2-3: two raw names collapse to one lossy text; the second is
    /// the rejected duplicate and its destination path is a populated
    /// directory. The shield for that text must cover EVERY raw entry
    /// sharing it — the directory is untouched, the first file is kept,
    /// and an unrelated extraneous entry is still planned.
    #[test]
    fn a_lossy_collision_shields_every_raw_entry_sharing_the_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("second")).unwrap();
        std::fs::write(dst.join("second/child.bin"), b"keep me").unwrap();
        std::fs::write(dst.join("first.bin"), b"landed").unwrap();
        std::fs::write(dst.join("extraneous.bin"), b"x").unwrap();
        let text = "caf\u{fffd}.txt".to_string();
        let raw = vec![
            RawNamedEntry {
                text: text.clone(),
                raw: b"first.bin".to_vec(),
            },
            RawNamedEntry {
                text: text.clone(),
                raw: b"second".to_vec(),
            },
        ];
        let shielded: HashSet<String> = HashSet::from([text]);
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &shielded, true, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("extraneous.bin")],
            "both raw identities are shielded; only the unrelated entry is planned: {plan:?}"
        );
        assert!(plan.dirs.is_empty(), "{plan:?}");
    }

    /// cr-fix3-1: a failed raw-named entry's lossy TEXT is a destination
    /// identity of its own only where raw names cannot be stored, or where
    /// a representable source entry carries that very name. On a
    /// byte-capable destination with neither, a valid-UTF-8 directory
    /// equal to the lossy rendering is unrelated and extraneous: it and
    /// its contents are planned, while the failed entry's decoded raw
    /// path stays shielded. (ASCII "raw" bytes keep this portable.)
    #[test]
    fn a_failed_raw_entry_shields_its_lossy_text_only_as_a_real_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let text = "caf\u{fffd}dir".to_string();
        std::fs::create_dir_all(dst.join(&text)).unwrap();
        std::fs::write(dst.join(&text).join("child.bin"), b"unrelated").unwrap();
        std::fs::create_dir_all(dst.join("realdir")).unwrap();
        std::fs::write(dst.join("realdir/child.bin"), b"keep me").unwrap();
        std::fs::write(dst.join("extraneous.bin"), b"x").unwrap();
        let raw = vec![RawNamedEntry {
            text: text.clone(),
            raw: b"realdir".to_vec(),
        }];
        let shielded: HashSet<String> = HashSet::from([text.clone()]);
        let filter = crate::fs_enum::FileFilter::default();
        let sorted = |mut paths: Vec<PathBuf>| {
            paths.sort();
            paths
        };

        // Storable, no representable entry of that name: the lossy-text
        // subtree is unrelated and planned; the raw subtree is shielded.
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &shielded, true, &filter)
            .unwrap();
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![
                dst.join("extraneous.bin"),
                dst.join(&text).join("child.bin")
            ]),
            "storable: the unrelated lossy-text subtree is planned: {plan:?}"
        );
        assert_eq!(
            plan.dirs,
            vec![dst.join(&text)],
            "storable: the unrelated lossy-text dir is planned: {plan:?}"
        );

        // Storable, and a representable source entry carries the text: the
        // failure may be that entry's, so its subtree is shielded too.
        let source_files: HashSet<String> = HashSet::from([text.clone()]);
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &raw, &shielded, true, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("extraneous.bin")],
            "storable + representable: the text subtree is kept: {plan:?}"
        );
        assert!(plan.dirs.is_empty(), "{plan:?}");

        // Unstorable: the text IS the entry's identity and stays shielded;
        // the raw bytes name nothing here, so `realdir` is extraneous.
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &shielded, false, &filter)
            .unwrap();
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![
                dst.join("extraneous.bin"),
                dst.join("realdir/child.bin")
            ]),
            "unstorable: the text subtree is kept: {plan:?}"
        );
        assert_eq!(plan.dirs, vec![dst.join("realdir")], "{plan:?}");

        // Storable, and NO raw entry claims the failed text: it is a
        // failure of its own (cr-ssc1-1) and keeps its shield, listed in
        // the manifest or not.
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &[], &shielded, true, &filter)
            .unwrap();
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![
                dst.join("extraneous.bin"),
                dst.join("realdir/child.bin")
            ]),
            "unclaimed: the failed text path keeps its shield: {plan:?}"
        );
        assert_eq!(plan.dirs, vec![dst.join("realdir")], "{plan:?}");
    }

    /// cr-ssc5-5: a raw-named source entry has ONE destination identity.
    /// Where raw names are storable, a distinct file under its lossy text
    /// is extraneous and is planned; where they are not, the text is the
    /// identity and is kept. (ASCII "raw" bytes keep this portable.)
    #[test]
    fn a_raw_named_entry_keeps_exactly_one_destination_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("real.bin"), b"raw-named file").unwrap();
        std::fs::write(dst.join("caf\u{fffd}.txt"), b"distinct lossy-text file").unwrap();
        let raw = vec![RawNamedEntry {
            text: "caf\u{fffd}.txt".to_string(),
            raw: b"real.bin".to_vec(),
        }];
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &HashSet::new(), true, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("caf\u{fffd}.txt")],
            "storable: the lossy-text neighbour is extraneous, the raw file is kept: {plan:?}"
        );
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &HashSet::new(), &raw, &HashSet::new(), false, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("real.bin")],
            "unstorable: the text is the identity and is kept: {plan:?}"
        );
    }

    #[test]
    fn foreign_raw_bytes_are_not_decoded_where_unstorable() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("extraneous.bin"), b"x").unwrap();
        std::fs::write(dst.join("caf\u{fffd}.txt"), b"text counterpart").unwrap();
        let source_files: HashSet<String> = HashSet::from(["caf\u{fffd}.txt".to_string()]);
        let raw = vec![RawNamedEntry {
            text: "caf\u{fffd}.txt".to_string(),
            raw: b"caf\xe9.txt".to_vec(),
        }];
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &raw, &HashSet::new(), false, &filter)
            .unwrap();
        assert_eq!(
            plan.files,
            vec![dst.join("extraneous.bin")],
            "only the unrelated entry is planned: {plan:?}"
        );
    }

    /// cr-fix1-1: a single-file source whose one file (relative path "")
    /// failed leaves a populated destination directory untouched — every
    /// entry descends from the empty failed path.
    #[test]
    fn an_empty_failed_path_shields_every_destination_descendant() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("b")).unwrap();
        std::fs::write(dst.join("a"), b"a").unwrap();
        std::fs::write(dst.join("b/c"), b"c").unwrap();
        let source_files: HashSet<String> = HashSet::from([String::new()]);
        let filter = crate::fs_enum::FileFilter::default();

        let shielded: HashSet<String> = HashSet::from([String::new()]);
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &[], &shielded, true, &filter)
            .unwrap();
        assert!(
            plan.files.is_empty() && plan.dirs.is_empty(),
            "nothing under a failed single-file root is deleted: {plan:?}"
        );

        // Control: with nothing shielded the same tree IS extraneous.
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &[], &HashSet::new(), true, &filter)
            .unwrap();
        assert_eq!(plan.files.len(), 2, "control: extraneous files are planned");
    }
}

#[cfg(test)]
mod identity_pairing_tests {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::hash::{Hash, Hasher};

    /// af-3: a destination filesystem whose pairing rule is a table — each
    /// `(spelling, on_disk)` row says the filesystem resolves `spelling`
    /// to the entry stored as `on_disk` — so the planner's identity pass
    /// is exercised on every platform, with the probes counted. A path
    /// exists when its on-disk spelling does; its identity is that
    /// spelling's hash.
    struct PairingFs {
        root: PathBuf,
        pairs: Vec<(&'static str, &'static str)>,
    }

    impl PairingFs {
        fn on_disk(&self, rel: &Path) -> PathBuf {
            rel.components()
                .map(|component| {
                    let typed = component.as_os_str().to_string_lossy();
                    self.pairs
                        .iter()
                        .find(|(spelling, _)| *spelling == typed)
                        .map(|(_, on_disk)| OsString::from(on_disk))
                        .unwrap_or_else(|| component.as_os_str().to_os_string())
                })
                .collect()
        }

        fn probe(&self, path: &Path) -> Option<(u64, u64)> {
            let rel = path.strip_prefix(&self.root).ok()?;
            let on_disk = self.on_disk(rel);
            std::fs::symlink_metadata(self.root.join(&on_disk)).ok()?;
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            on_disk.hash(&mut hasher);
            Some((1, hasher.finish()))
        }
    }

    fn plan_with(
        fs: &PairingFs,
        source_files: &[&str],
        shielded: &[&str],
    ) -> (MirrorDeletionPlan, usize) {
        let source_files: HashSet<String> = source_files.iter().map(|s| s.to_string()).collect();
        let shielded: HashSet<String> = shielded.iter().map(|s| s.to_string()).collect();
        let filter = crate::fs_enum::FileFilter::default();
        let mut probes = 0usize;
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions_with_probe(
                &fs.root,
                &source_files,
                &[],
                &shielded,
                &[],
                true,
                &filter,
                None,
                &mut |path| {
                    probes += 1;
                    fs.probe(path)
                },
            )
            .unwrap();
        (plan, probes)
    }

    fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        paths.sort();
        paths
    }

    /// FAST: a pure-ASCII tree with stale destination entries and new
    /// source entries in the same directories, an empty destination (a
    /// first sync) and a synced non-ASCII tree all plan without one
    /// identity probe.
    #[test]
    fn ascii_first_sync_and_synced_trees_probe_no_identities() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("dir")).unwrap();
        std::fs::write(dst.join("keep.txt"), b"k").unwrap();
        std::fs::write(dst.join("stale.txt"), b"s").unwrap();
        std::fs::write(dst.join("dir/stale.txt"), b"s").unwrap();
        let fs = PairingFs {
            root: dst.clone(),
            pairs: vec![],
        };
        let (plan, probes) = plan_with(&fs, &["keep.txt", "dir/new.txt", "other/new.txt"], &[]);
        assert_eq!(probes, 0, "a pure-ASCII tree is never probed");
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![dst.join("stale.txt"), dst.join("dir/stale.txt")]),
        );
        assert!(plan.dirs.is_empty(), "{plan:?}");

        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let fs = PairingFs {
            root: empty,
            pairs: vec![],
        };
        let (plan, probes) = plan_with(&fs, &["\u{fc}bung/notes.txt", "caf\u{e9}.txt"], &[]);
        assert_eq!(
            probes, 0,
            "a first sync has no destination candidate to pair"
        );
        assert!(plan.files.is_empty() && plan.dirs.is_empty(), "{plan:?}");

        let synced = tmp.path().join("synced");
        std::fs::create_dir_all(synced.join("\u{fc}bung")).unwrap();
        std::fs::write(synced.join("\u{fc}bung/notes.txt"), b"n").unwrap();
        let fs = PairingFs {
            root: synced,
            pairs: vec![],
        };
        let (plan, probes) = plan_with(&fs, &["\u{fc}bung/notes.txt"], &[]);
        assert_eq!(
            probes, 0,
            "a synced tree has nothing unmatched on either side"
        );
        assert!(plan.files.is_empty() && plan.dirs.is_empty(), "{plan:?}");
    }

    /// AC-3: the destination stores the kept source directory `bß` as the
    /// ASCII spelling `bSS` (APFS folds `ß` to `SS`). The directory and
    /// the kept file inside it are kept — the child meets its source
    /// spelling through the paired directory — while a stale child of the
    /// same directory and an unrelated entry are still planned.
    #[test]
    fn an_ascii_destination_spelling_of_a_kept_non_ascii_directory_is_kept_with_its_children() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("bSS")).unwrap();
        std::fs::write(dst.join("bSS/a.txt"), b"kept").unwrap();
        std::fs::write(dst.join("bSS/stale.txt"), b"stale").unwrap();
        std::fs::write(dst.join("other.txt"), b"x").unwrap();
        let fs = PairingFs {
            root: dst.clone(),
            pairs: vec![("b\u{df}", "bSS")],
        };
        let (plan, probes) = plan_with(&fs, &["b\u{df}/a.txt"], &[]);
        assert!(probes > 0, "the candidate directory is probed");
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![dst.join("bSS/stale.txt"), dst.join("other.txt")]),
        );
        assert!(
            plan.dirs.is_empty(),
            "the paired directory is kept: {plan:?}"
        );
    }

    /// AC-3: a failed source path `ς` is stored at the destination as
    /// `σ` (APFS and NTFS pair the sigmas). The directory under that
    /// spelling is shielded with everything in it; an unrelated entry is
    /// still planned. Control: with nothing failed and nothing kept, the
    /// same directory is extraneous.
    #[test]
    fn a_destination_spelling_the_filesystem_pairs_with_a_failed_path_is_shielded() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("\u{3c3}")).unwrap();
        std::fs::write(dst.join("\u{3c3}/child.bin"), b"keep me").unwrap();
        std::fs::write(dst.join("extraneous.bin"), b"x").unwrap();
        let fs = PairingFs {
            root: dst.clone(),
            pairs: vec![("\u{3c2}", "\u{3c3}")],
        };
        let (plan, probes) = plan_with(&fs, &[], &["\u{3c2}"]);
        assert!(probes > 0);
        assert_eq!(plan.files, vec![dst.join("extraneous.bin")], "{plan:?}");
        assert!(plan.dirs.is_empty(), "{plan:?}");

        let (plan, _) = plan_with(&fs, &[], &[]);
        assert_eq!(
            sorted(plan.files.clone()),
            sorted(vec![
                dst.join("extraneous.bin"),
                dst.join("\u{3c3}/child.bin")
            ]),
            "control: unshielded, the directory is extraneous: {plan:?}"
        );
        assert_eq!(plan.dirs, vec![dst.join("\u{3c3}")]);
    }

    /// AC-3: the source's NFC `café.txt` is stored at the destination in
    /// NFD (APFS pairs the two); the file is kept and a stale neighbour
    /// is planned.
    #[test]
    fn nfc_and_nfd_spellings_pair_through_the_filesystem() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("cafe\u{301}.txt"), b"kept").unwrap();
        std::fs::write(dst.join("stale.txt"), b"stale").unwrap();
        let fs = PairingFs {
            root: dst.clone(),
            pairs: vec![("caf\u{e9}.txt", "cafe\u{301}.txt")],
        };
        let (plan, _) = plan_with(&fs, &["caf\u{e9}.txt"], &[]);
        assert_eq!(plan.files, vec![dst.join("stale.txt")], "{plan:?}");
        assert!(plan.dirs.is_empty(), "{plan:?}");
    }

    /// AC-3 on the real filesystem: NTFS and APFS pair `Übung` with
    /// `übung`, which the key folds in memory. Runs on the
    /// case-insensitive-default platforms only. (NTFS pairs simple case
    /// mappings only — measured 2026-10-21 on this repo's Windows host, it
    /// resolves neither `ς` to `σ`, NFD to NFC, nor `ẞ` to `ß` — so no
    /// plain name reaches the identity pass there; see the APFS test.)
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn unicode_case_spellings_are_kept_on_case_insensitive_platforms() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("\u{dc}bung")).unwrap();
        std::fs::write(dst.join("\u{dc}bung/notes.txt"), b"kept").unwrap();
        std::fs::write(dst.join("stale.txt"), b"stale").unwrap();
        let source_files: HashSet<String> = HashSet::from(["\u{fc}bung/notes.txt".to_string()]);
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &[], &HashSet::new(), true, &filter)
            .unwrap();
        assert_eq!(plan.files, vec![dst.join("stale.txt")], "{plan:?}");
        assert!(plan.dirs.is_empty(), "{plan:?}");
    }

    /// AC-3 on APFS, through the filesystem's own pairing rather than the
    /// key: the source's final sigma `ς` is kept under the destination's
    /// `σ`, and its NFC `café` under the destination's NFD spelling.
    #[cfg(target_os = "macos")]
    #[test]
    fn sigma_and_nfd_spellings_are_kept_on_apfs() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("\u{3c3}.txt"), b"kept").unwrap();
        std::fs::write(dst.join("cafe\u{301}.txt"), b"kept").unwrap();
        std::fs::write(dst.join("stale.txt"), b"stale").unwrap();
        let source_files: HashSet<String> =
            HashSet::from(["\u{3c2}.txt".to_string(), "caf\u{e9}.txt".to_string()]);
        let filter = crate::fs_enum::FileFilter::default();
        let plan = MirrorPlanner::new(false)
            .plan_session_deletions(&dst, &source_files, &[], &HashSet::new(), true, &filter)
            .unwrap();
        assert_eq!(plan.files, vec![dst.join("stale.txt")], "{plan:?}");
        assert!(plan.dirs.is_empty(), "{plan:?}");
    }

    /// cr-ecm5-5: under a list of exact names only what the list names can
    /// be deleted — a listed file the source no longer has, a listed
    /// directory — and never a directory it does not name, empty or not,
    /// on one side or both. A list that names nothing plans nothing. With
    /// no list the same tree does plan its empty directories (transfers do
    /// not carry empty directories; that rule is older and unchanged).
    #[test]
    fn under_a_list_of_names_a_directory_it_does_not_name_is_never_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        for dir in [
            "empty-on-both",
            "only-here",
            "sub/empty-below",
            "listed-dir",
        ] {
            std::fs::create_dir_all(dst.join(dir)).unwrap();
        }
        for file in ["gone.txt", "unlisted.txt", "sub/old.txt"] {
            std::fs::write(dst.join(file), b"x").unwrap();
        }
        let source_files: HashSet<String> = ["a.txt".to_string()].into();
        let plan = |filter: &FileFilter| {
            let plan = MirrorPlanner::new(false)
                .plan_session_deletions(&dst, &source_files, &[], &HashSet::new(), true, filter)
                .unwrap();
            let rel = |paths: Vec<PathBuf>| -> Vec<String> {
                let mut rels: Vec<String> = paths
                    .iter()
                    .map(|path| {
                        path.strip_prefix(&dst)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .collect();
                rels.sort();
                rels
            };
            (rel(plan.files), rel(plan.dirs))
        };

        let mut listed = FileFilter::default();
        listed.files_from = Some(
            ["a.txt", "gone.txt", "listed-dir"]
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        );
        assert_eq!(
            plan(&listed),
            (vec!["gone.txt".to_string()], vec!["listed-dir".to_string()]),
            "what the list names, and nothing else"
        );

        let mut nothing = FileFilter::default();
        nothing.files_from = Some(HashSet::new());
        assert_eq!(
            plan(&nothing),
            (vec![], vec![]),
            "a list that names nothing"
        );

        // No list: every destination entry the source lacks is planned, the
        // empty directories among them.
        let (files, dirs) = plan(&FileFilter::default());
        assert_eq!(files, ["gone.txt", "sub/old.txt", "unlisted.txt"]);
        assert_eq!(
            dirs,
            [
                "empty-on-both",
                "listed-dir",
                "only-here",
                "sub",
                "sub/empty-below"
            ]
        );
    }
}

#[cfg(test)]
mod casefold_tests {
    use super::CasefoldKey;
    use std::path::Path;

    // af-3: the fold is Unicode lowercase, not ASCII — `Übung` and `übung`
    // are one entry on NTFS and APFS.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn casefold_folds_unicode_case_on_case_insensitive_platforms() {
        assert_eq!(
            CasefoldKey::new(Path::new("\u{dc}bung/\u{3a3}.TXT")),
            CasefoldKey::new(Path::new("\u{fc}bung/\u{3c3}.txt"))
        );
    }

    // On NTFS/APFS the mirror keep-set must treat `Foo.txt` and `foo.txt` as
    // the same file, or the session mirror deletes a just-written file whose
    // wire case differs from the dest-FS case (review otp-6b F1). Runs on
    // Windows/macOS CI (the case-insensitive-default platforms); a Linux dev
    // box cannot exercise it — see the exact-match test below.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn casefold_folds_case_on_case_insensitive_platforms() {
        assert_eq!(
            CasefoldKey::new(Path::new("Dir/Foo.TXT")),
            CasefoldKey::new(Path::new("dir/foo.txt"))
        );
    }

    // On ext4/xfs the wire case and dest-FS case always agree, so the key
    // stays exact: `Foo.txt` and `foo.txt` are distinct files and a mirror
    // deletes the one absent from the source. Pins that the macOS fold above
    // did not leak into the case-sensitive default.
    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn casefold_is_exact_on_case_sensitive_platforms() {
        assert_ne!(
            CasefoldKey::new(Path::new("Foo.txt")),
            CasefoldKey::new(Path::new("foo.txt"))
        );
    }
}

/// TREE_FIDELITY D2 and D10 (slice 2): `mirror`'s walk of its DESTINATION
/// goes by descriptor, as the source's does: a destination directory
/// exchanged for a link out of the destination while the walk reads it is
/// not walked through, and nothing of what the link leads to is planned for
/// deletion. The control, nothing exchanged, plans the directory's file.
/// Walked by path, the files outside were planned as the destination's.
#[cfg(all(test, unix))]
mod destination_walk_tests {
    use super::*;

    #[test]
    fn the_destination_is_walked_never_through_a_link_put_on_its_way() {
        for exchanged in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let (dst, outside, aside) =
                (base.join("dst"), base.join("outside"), base.join("aside"));
            std::fs::create_dir_all(dst.join("d")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(&aside).unwrap();
            std::fs::write(dst.join("keep.txt"), b"kept").unwrap();
            std::fs::write(dst.join("d/stale.txt"), b"stale").unwrap();
            std::fs::write(outside.join("precious.txt"), b"precious").unwrap();
            let _seam = exchanged.then(|| {
                crate::enumeration::walk_by_descriptor_tests::exchange_for_a_link_before_it_is_entered(
                    &dst,
                    "d",
                    &aside.join("d"),
                    &outside,
                )
            });
            let source_files: HashSet<String> = HashSet::from(["keep.txt".to_string()]);
            let plan = MirrorPlanner::new(false)
                .plan_session_deletions(
                    &dst,
                    &source_files,
                    &[],
                    &HashSet::new(),
                    true,
                    &FileFilter::default(),
                )
                .unwrap();
            assert_eq!(
                std::fs::symlink_metadata(dst.join("d")).is_ok_and(|d| d.is_symlink()),
                exchanged,
                "the seam ran"
            );
            assert!(
                !plan.files.iter().any(|file| file.ends_with("precious.txt")),
                "exchanged {exchanged}: what lies outside was planned: {plan:?}"
            );
            if !exchanged {
                assert_eq!(plan.files, vec![dst.join("d/stale.txt")], "{plan:?}");
            }
        }
    }
}

/// TREE_FIDELITY D8 (slice 5): the way from a destination link, on a model
/// of a tree — no filesystem, so on every system alike.
#[cfg(test)]
mod the_way_tests {
    use super::{the_way, Met};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// A tree of names: each a link (holding its target), a directory, or a
    /// file.
    fn walk(tree: &[(&str, Option<&str>, Met)], start: &str, roots: &[&Path]) -> Vec<PathBuf> {
        let kinds: HashMap<PathBuf, (Met, Option<Vec<u8>>)> = tree
            .iter()
            .map(|(name, target, met)| {
                (
                    PathBuf::from(name),
                    (*met, target.map(|t| t.as_bytes().to_vec())),
                )
            })
            .collect();
        let mut look = |at: &Path| kinds.get(at).map(|(met, _)| *met);
        let mut read = |at: &Path| kinds.get(at).and_then(|(_, target)| target.clone());
        the_way(Path::new(start), roots, &mut look, &mut read)
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_chain_of_links_to_a_file_is_the_way_and_ends_at_the_file() {
        let tree = [
            ("report", Some("middle"), Met::Link),
            ("middle", Some("deep/backing"), Met::Link),
            ("deep", None, Met::Directory),
            ("deep/backing", None, Met::Other),
        ];
        assert_eq!(
            walk(&tree, "report", &[]),
            paths(&["report", "middle", "deep", "deep/backing"])
        );
    }

    #[test]
    fn a_link_to_a_directory_keeps_the_directory_and_the_way_up_and_down() {
        let tree = [
            ("a", None, Met::Directory),
            ("a/album", Some("../shelf/storage"), Met::Link),
            ("shelf", None, Met::Directory),
            ("shelf/storage", None, Met::Directory),
        ];
        assert_eq!(
            walk(&tree, "a/album", &[]),
            paths(&["a", "a/album", "shelf", "shelf/storage"])
        );
    }

    #[test]
    fn an_absolute_link_is_walked_from_the_root_only_where_it_names_a_place_beneath_it() {
        // `elsewhere/real` stands beneath the root too: a way out is not
        // taken to name it.
        let tree = [
            ("in", Some("/dst/real"), Met::Link),
            ("out", Some("/elsewhere/real"), Met::Link),
            ("real", None, Met::Other),
            ("elsewhere", None, Met::Directory),
            ("elsewhere/real", None, Met::Other),
        ];
        let roots = [Path::new("/dst")];
        assert_eq!(walk(&tree, "in", &roots), paths(&["in", "real"]));
        assert_eq!(walk(&tree, "out", &roots), paths(&["out"]));
    }

    /// ci-win-absolute-link-way: a link's target with a root, read by each
    /// system's rule — run here for both, so that Windows' is proved where it
    /// cannot be run. On Windows `/dst/real` is rooted (`is_absolute` says it
    /// is not: it has no drive), its root was dropped (it was rebuilt as a
    /// wire name, split at `/`), and it was walked from the link's directory;
    /// a drive's target did not match the root's verbatim name.
    #[test]
    fn a_rooted_target_names_a_place_beneath_the_root_by_each_systems_rule() {
        use super::{beneath_a_root, rooted, Rooted};
        let beneath = |target: &str, roots: &[&str], windows: bool| {
            let roots: Vec<&Path> = roots.iter().map(Path::new).collect();
            beneath_a_root(target.as_bytes(), &roots, windows).map(|names| {
                names
                    .iter()
                    .map(|name| String::from_utf8_lossy(name).into_owned())
                    .collect::<Vec<_>>()
            })
        };
        let names = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        // Unix: `/` alone separates; `\` and `:` are letters of a name.
        for (target, rooted_as) in [
            ("/dst/real", true),
            ("dst/real", false),
            (r"\dst\real", false),
            (r"C:\dst", false),
        ] {
            assert_eq!(
                matches!(rooted(target.as_bytes(), false), Rooted::Root { .. }),
                rooted_as,
                "{target}"
            );
        }
        let unix_roots = ["dst", "/dst"];
        assert_eq!(beneath("/dst/real", &unix_roots, false), names(&["real"]));
        assert_eq!(
            beneath("/dst//./real/", &unix_roots, false),
            names(&["real"])
        );
        assert_eq!(beneath("/DST/real", &unix_roots, false), None);
        assert_eq!(beneath("/elsewhere/real", &unix_roots, false), None);
        // As `Path::strip_prefix` gave it: the walk then ends at the `..`
        // that climbs above the root.
        assert_eq!(
            beneath("/dst/../dst/real", &unix_roots, false),
            names(&["..", "dst", "real"])
        );
        // Windows: the root as typed, and as `canonicalize` gives it.
        let windows_roots = ["dst", r"\\?\C:\Users\me\dst"];
        for (target, found) in [
            (r"C:\Users\me\dst\real", names(&["real"])),
            (r"c:\USERS\Me\DST\real", names(&["real"])),
            ("C:/Users/me/dst/sub/real", names(&["sub", "real"])),
            (r"\\?\C:\Users\me\dst\real", names(&["real"])),
            (r"\\.\C:\Users\me\dst\real", names(&["real"])),
            // The root of the link's own volume, which is the root's.
            (r"\Users\me\dst\real", names(&["real"])),
            (r"/Users/me/dst/.\real", names(&["real"])),
            (r"C:\Users\me\dst", names(&[])),
            // Another drive, a place above or beside the root, a drive's own
            // current directory, a device.
            (r"D:\Users\me\dst\real", None),
            (r"C:\Users\me\elsewhere\real", None),
            (r"C:\Users\me", None),
            (r"C:Users\me\dst\real", None),
            (r"\\?\Volume{0}\Users\me\dst\real", None),
        ] {
            assert_eq!(beneath(target, &windows_roots, true), found, "{target}");
        }
        assert_eq!(
            rooted(br"C:Users\me", true),
            Rooted::Unknown,
            "a drive's own current directory"
        );
        assert_eq!(rooted(br"dst\real", true), Rooted::Relative);
        assert_eq!(rooted(b"dst/real", true), Rooted::Relative);
        // A share, plain and verbatim.
        for root in [r"\\server\share\dst", r"\\?\UNC\server\share\dst"] {
            for target in [
                r"\\server\share\dst\real",
                r"\\SERVER\Share\dst\real",
                r"\\?\UNC\server\share\dst\real",
                "//server/share/dst/real",
            ] {
                assert_eq!(
                    beneath(target, &[root], true),
                    names(&["real"]),
                    "{target} under {root}"
                );
            }
            assert_eq!(beneath(r"\\other\share\dst\real", &[root], true), None);
            assert_eq!(beneath(r"C:\dst\real", &[root], true), None);
        }
    }

    /// ci-win-absolute-link-way, on the system it is about: Windows' own
    /// roots — as typed and as `canonicalize` gives them — and its spellings
    /// of a target beneath them. Runs on Windows only; the rule itself is
    /// proved everywhere above.
    #[cfg(windows)]
    #[test]
    fn a_windows_link_is_walked_from_the_root_by_every_spelling_of_it() {
        let tree = [
            ("real", None, Met::Other),
            ("in", Some(r"C:\Users\me\dst\real"), Met::Link),
        ];
        let roots = [
            Path::new(r"C:\Users\me\dst"),
            Path::new(r"\\?\C:\Users\me\dst"),
        ];
        for target in [
            r"C:\Users\me\dst\real",
            r"\\?\C:\Users\me\dst\real",
            r"\Users\me\dst\real",
            "C:/Users/me/dst/real",
            "/Users/me/dst/real",
        ] {
            let tree = [tree[0], ("in", Some(target), Met::Link)];
            assert_eq!(
                walk(&tree, "in", &roots),
                paths(&["in", "real"]),
                "{target}"
            );
        }
        let tree = [tree[0], ("in", Some(r"D:\Users\me\dst\real"), Met::Link)];
        assert_eq!(walk(&tree, "in", &roots), paths(&["in"]));
    }

    #[test]
    fn a_way_above_the_root_round_a_loop_or_to_nothing_ends_where_it_leaves() {
        let tree = [
            ("up", Some("../../x"), Met::Link),
            ("loop", Some("loop"), Met::Link),
            ("dangling", Some("nothing/there"), Met::Link),
        ];
        assert_eq!(walk(&tree, "up", &[]), paths(&["up"]));
        let looped = walk(&tree, "loop", &[]);
        assert!(
            looped.len() == super::MAX_LINKS_ON_A_WAY + 1
                && looped.iter().all(|at| at == Path::new("loop")),
            "bounded: {looped:?}"
        );
        assert_eq!(walk(&tree, "dangling", &[]), paths(&["dangling"]));
    }
}
