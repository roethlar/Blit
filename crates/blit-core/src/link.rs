//! Links carried as links (TREE_FIDELITY slice 5, D1, D2, D5, D6, D12;
//! D-2026-11-27-4: "carry them as links — a link is made again as a link at
//! the destination, never followed").
//!
//! A link below a transfer's source is a manifest entry of its own kind
//! (`ManifestEntryKind::Link`) that carries what the link holds
//! ([`LinkTarget`]): its target as BYTES — exactly what the system gave when
//! the link was read in the directory the walk holds, never a text made for
//! showing (D-2026-11-24-1) — the family of system that stored them, and,
//! where the source knows it, whether it leads to a directory. It has no
//! payload: it is never asked for, never put in a tar shard, never resumed
//! and never hashed. A link is data: the source never follows one and never
//! enters one, and the destination makes it, in the directory that holds
//! it, without looking at where it leads.
//!
//! Where links are carried, for now (D12): a source on Linux or macOS sends
//! its links (the Unix walk, `readlinkat`); a Windows source does not yet —
//! there a link stays what slice 4 made it, not carried. A link's entry is
//! made at a Linux destination only; at a Windows or a macOS one it fails in
//! a kind of its own ([`LinkFailure::NotOnThisSystem`]), what stands at its
//! name left — neither has the operations by descriptor a made link needs,
//! and neither can be run here. A target stored by the other family of
//! system fails in a kind of its own too ([`LinkFailure::OtherFamily`]):
//! putting one together for the destination is D6, the next job's.

use crate::generated::{FileHeader, LinkFailure, LinkFamily, LinkPointsTo, LinkTarget};

/// The family of system this build runs on — the rules a link's target it
/// reads is stored by.
pub fn family_here() -> LinkFamily {
    if cfg!(windows) {
        LinkFamily::Windows
    } else {
        LinkFamily::Unix
    }
}

/// The entry of the link named `relative_path` below the source (its exact
/// bytes `raw_relative_path` where its name is not text), holding `target`
/// as this system stored it. It carries nothing else: no size, no time, no
/// mode.
pub fn header(
    relative_path: String,
    raw_relative_path: Option<Vec<u8>>,
    target: Vec<u8>,
    points_to: LinkPointsTo,
) -> FileHeader {
    FileHeader {
        relative_path,
        raw_relative_path,
        kind: crate::generated::ManifestEntryKind::Link as i32,
        link: Some(Box::new(LinkTarget {
            target,
            family: family_here() as i32,
            points_to: points_to as i32,
        })),
        ..FileHeader::default()
    }
}

/// What a link's entry holds; `None` for an entry that is no link.
pub fn target_of(header: &FileHeader) -> Option<&LinkTarget> {
    if crate::entry_kind::is_link(header) {
        header.link.as_deref()
    } else {
        None
    }
}

/// TREE_FIDELITY D1: how a link's entry — or an entry that carries what a
/// link holds — breaks the contract, if it does: a link that holds no
/// target, a target with a NUL in it (no system stores one), a family or a
/// kind of target this contract does not have, a link that carries a file's
/// metadata (a size, a time, a mode, a checksum, Windows metadata); or an
/// entry of another kind that carries a link's target. The peer's breach,
/// refused at intake before anything is made.
pub fn breach(header: &FileHeader) -> Option<String> {
    let name = &header.relative_path;
    if !crate::entry_kind::is_link(header) {
        return header
            .link
            .is_some()
            .then(|| format!("manifest entry '{name}' is no link and carries a link's target"));
    }
    let Some(link) = header.link.as_deref() else {
        return Some(format!(
            "manifest entry '{name}' is a link that holds no target"
        ));
    };
    if link.target.is_empty() {
        return Some(format!(
            "manifest entry '{name}' is a link whose target is empty"
        ));
    }
    if link.target.contains(&0) {
        return Some(format!(
            "manifest entry '{name}' is a link whose target holds a NUL byte"
        ));
    }
    if !matches!(
        LinkFamily::try_from(link.family),
        Ok(LinkFamily::Unix | LinkFamily::Windows)
    ) {
        return Some(format!(
            "manifest entry '{name}' is a link stored by a family of system this contract \
             does not have ({})",
            link.family
        ));
    }
    if LinkPointsTo::try_from(link.points_to).is_err() {
        return Some(format!(
            "manifest entry '{name}' is a link that leads to a kind this contract does not \
             have ({})",
            link.points_to
        ));
    }
    let metadata = header.size != 0
        || header.mtime_seconds != 0
        || header.permissions != 0
        || !header.checksum.is_empty()
        || header.windows_metadata.is_some();
    metadata.then(|| format!("manifest entry '{name}' is a link that carries a file's metadata"))
}

/// TREE_FIDELITY D6: what a link made here of `link` must hold — the bytes it
/// is made with, and the bytes a link standing at its name must hold to be
/// up to date (`mirror`'s comparison asks this same function) — or why none
/// is made here: this system makes no links (D12), or [`must_hold`] refuses.
pub fn made_here(link: &LinkTarget) -> Result<&[u8], LinkFailure> {
    if let Some(refused) = system_refuses() {
        return Err(refused);
    }
    must_hold(link)
}

/// TREE_FIDELITY D6, D11: what a link of `link` holds on a system of this
/// family, whether or not this one makes links — the rule [`made_here`]
/// makes a link by, and `check` compares a link standing with. Within one
/// family the target, byte for byte; a target of the other family is not
/// put together yet (the next job's).
pub fn must_hold(link: &LinkTarget) -> Result<&[u8], LinkFailure> {
    match LinkFamily::try_from(link.family) {
        Ok(family) if family == family_here() => Ok(&link.target),
        _ => Err(LinkFailure::OtherFamily),
    }
}

/// TREE_FIDELITY D12: whether links are made on the system this build runs
/// on — `Some` where they are not carried to it yet. Linux makes them; a
/// Windows destination has none of slice 2's operations by descriptor, and a
/// macOS one's local copy still acts by name, so neither does (neither can be
/// run here).
pub fn system_refuses() -> Option<LinkFailure> {
    refused_on(System::here())
}

/// The systems [`refused_on`] answers for — named so that its answer for
/// each can be guarded where any of them runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum System {
    Linux,
    MacOs,
    Windows,
    /// Another Unix (the BSDs): the Unix walk and the held parent of slice 2
    /// stand there as on macOS — links are not made there either.
    OtherUnix,
}

impl System {
    /// The system this build runs on.
    pub fn here() -> Self {
        if cfg!(target_os = "linux") || cfg!(target_os = "android") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::OtherUnix
        }
    }
}

/// [`system_refuses`] for `system`.
pub fn refused_on(system: System) -> Option<LinkFailure> {
    match system {
        System::Linux => None,
        System::MacOs | System::Windows | System::OtherUnix => Some(LinkFailure::NotOnThisSystem),
    }
}

/// [`system_refuses`] for a destination whose root is `dst_root` — the
/// system's answer, or, under test, the answer a guard gave it
/// ([`links_refused_beneath`]): what a Windows or a macOS destination does
/// with a link's entry, run where links are made.
pub(crate) fn refused_at(_dst_root: &std::path::Path) -> Option<LinkFailure> {
    #[cfg(test)]
    if LINKS_REFUSED_BENEATH
        .lock()
        .is_ok_and(|beneath| beneath.iter().any(|under| _dst_root.starts_with(under)))
    {
        return Some(LinkFailure::NotOnThisSystem);
    }
    system_refuses()
}

/// Test seam: destinations at or beneath these paths answer as a system
/// links are not carried to yet. Production never sets it.
#[cfg(test)]
static LINKS_REFUSED_BENEATH: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// While the value lives, a destination at or beneath `under` answers as a
/// Windows or a macOS one does ([`refused_at`]).
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn links_refused_beneath(under: &std::path::Path) -> impl Drop {
    struct Cleared(std::path::PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut beneath) = LINKS_REFUSED_BENEATH.lock() {
                beneath.retain(|at| at != &self.0);
            }
        }
    }
    LINKS_REFUSED_BENEATH
        .lock()
        .expect("links-refused seams")
        .push(under.to_path_buf());
    Cleared(under.to_path_buf())
}

/// What is said of a link's entry that was not made for `failure` — for
/// people; the kind is the failure's ([`crate::generated::FileFailure`]'s
/// `link_failure`).
pub fn reason(failure: LinkFailure) -> &'static str {
    match failure {
        LinkFailure::None => "the link is not made",
        LinkFailure::NotOnThisSystem => {
            "links are not carried to this system yet: the link is not made, and what stands at \
             its name is left"
        }
        LinkFailure::NotOnThisFilesystem => {
            "the destination's filesystem makes no links: the link is not made, and what stands \
             at its name is left"
        }
        LinkFailure::OtherFamily => {
            "the link's target was stored by the other family of system (Windows and Unix), and \
             links are not carried between the two yet: the link is not made, and what stands at \
             its name is left"
        }
    }
}

/// TREE_FIDELITY D5, D7 (slice 5): one link a destination is to make — its
/// entry, and what its comparison found standing at its name that the link
/// replaces: nothing (`None`), or a link holding another target, or a file,
/// each by which it is. The replacement is made in place (D-2026-11-23-1, no
/// staging): what stands is removed, only while it is still what was found,
/// and the link made at the empty name.
#[derive(Debug, Clone)]
pub struct LinkToMake {
    pub header: FileHeader,
    pub replacing: Option<Replaced>,
}

/// What a link replaces at its name, as its comparison found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replaced {
    /// Which it is (its device and number), looked at as itself.
    pub identity: crate::claims::FileIdentity,
    /// A link (holding another target) — else a regular file.
    pub link: bool,
}

impl LinkToMake {
    /// A link to make where nothing stands.
    pub fn new(header: FileHeader) -> Self {
        Self {
            header,
            replacing: None,
        }
    }
}

/// tf-5a mend 2: the filesystems known, by their own number (`statfs`'s
/// `f_type`), to make no symbolic links: FAT (vfat, `MSDOS_SUPER_MAGIC`) and
/// exFAT. A destination on one is refused a link before any file standing at
/// its name is removed. Wrong, the table refuses a link (exit 2); it never
/// loses a file.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) const MAKES_NO_LINKS: [i64; 2] = [0x4d44, 0x2011_BAB0];

/// tf-5a mend 2: whether the filesystem numbered `magic` is one known to
/// make no links ([`MAKES_NO_LINKS`]).
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn filesystem_makes_no_links(magic: i64) -> bool {
    MAKES_NO_LINKS.contains(&magic)
}

/// TREE_FIDELITY D5, D7, D8 (slice 5): why one link was not made — told by
/// this type to the sink that says it and claims by it, never by words.
#[derive(Debug)]
// Off Unix no link is made: only the refusal is ever given.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum NotMade {
    /// Something stands at the name (the system's `EEXIST`) — this, where
    /// it could be looked at. Left as it is.
    Stands(Option<crate::claims::FileIdentity>),
    /// What was to be replaced is no longer what the comparison found at the
    /// name: left as it is.
    Changed,
    /// What was to be replaced is an entry this run vouched for under
    /// another source name (TRANSFER_RULINGS T2): never made over.
    Clash(crate::claims::SameFile),
    /// The cut between a replacement's two steps: what stood at the name was
    /// removed, and the link could not be made. The name is empty; the next
    /// run's comparison finds nothing there and makes the link.
    Emptied(std::io::Error),
    /// tf-5a mend 2: that cut, where the making was refused as the
    /// filesystem's "none" ([`filesystem_makes_none`]): the file is removed,
    /// and the run makes no other link on that filesystem — the device of
    /// the directory that holds it (`tf-5l`; `None` where it could not be
    /// told: then none at all) — and removes nothing more for one there.
    EmptiedNoLinksHere(std::io::Error, Option<u64>),
    /// The filesystem of the directory that holds the link makes no links —
    /// that directory's device (`tf-5l`, ledger F105; `None` where it could
    /// not be told): found by this making, or by an earlier one there.
    NoLinksHere(Option<u64>),
    /// tf-5a mend 3: the filesystem of the directory that holds the link is
    /// one known to make none ([`filesystem_makes_no_links`]): that link
    /// fails, the file at its name not removed; the run goes on, asking of
    /// each directory's own.
    FilesystemMakesNone,
    /// Anything else; nothing at the name was changed.
    Failed(std::io::Error),
}

/// The word `--json`, a log and a record give a link's failure of its own
/// kind; `None` for none.
pub fn failure_word(failure: LinkFailure) -> Option<&'static str> {
    match failure {
        LinkFailure::None => None,
        LinkFailure::NotOnThisSystem => Some("not_on_this_system"),
        LinkFailure::NotOnThisFilesystem => Some("not_on_this_filesystem"),
        LinkFailure::OtherFamily => Some("other_family"),
    }
}

/// TREE_FIDELITY D5: a link's wire name taken apart — the name of the
/// directory that holds it (its text, and its bytes where the name carries
/// bytes) and the link's own last name, as bytes. A link is made, replaced
/// and removed in that directory; only that directory's place is resolved
/// within the destination, and the name in it is never followed.
pub(crate) fn split_name(text: &str, raw: Option<&[u8]>) -> (String, Option<Vec<u8>>, Vec<u8>) {
    let text = text.trim_end_matches('/');
    let (parent_text, last_text) = match text.rfind('/') {
        Some(at) => (&text[..at], &text[at + 1..]),
        None => ("", text),
    };
    match raw {
        Some(raw) => {
            let mut raw = raw;
            while let Some((b'/', rest)) = raw.split_last() {
                raw = rest;
            }
            match raw.iter().rposition(|byte| *byte == b'/') {
                Some(at) => (
                    parent_text.to_string(),
                    Some(raw[..at].to_vec()),
                    raw[at + 1..].to_vec(),
                ),
                None => (parent_text.to_string(), None, raw.to_vec()),
            }
        }
        None => (parent_text.to_string(), None, last_text.as_bytes().to_vec()),
    }
}

/// TREE_FIDELITY D5: whether the system's refusal to make a link says that
/// the filesystem makes none (`EPERM` is symlink(2)'s word for it; a
/// filesystem that does not support the call at all says `EOPNOTSUPP` or
/// `ENOSYS`) — asked once a run, never of each link.
pub fn filesystem_makes_none(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// TREE_FIDELITY D1, D2: whether the link `name`, read in the directory
/// `parent_rel` below a source whose root is held at `root`, leads to a
/// directory — where its target resolves BENEATH that root, by the kernel's
/// own walk refusing any way out (`openat2`, `RESOLVE_BENEATH`, no magic
/// links): an absolute target, one that leads out, and one that leads
/// nowhere are not known, and nothing outside the source is looked at. Off
/// Linux, where there is no such walk, never known — never a guess.
#[cfg(unix)]
pub(crate) fn points_to_beneath(
    root: std::os::unix::io::RawFd,
    parent_rel: &std::path::Path,
    target: &[u8],
) -> LinkPointsTo {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let target = std::path::Path::new(std::ffi::OsStr::from_bytes(target));
        if target.is_absolute() {
            return LinkPointsTo::NotKnown;
        }
        let place = if parent_rel.as_os_str().is_empty() {
            target.to_path_buf()
        } else {
            parent_rel.join(target)
        };
        let resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
        let open = |flags: libc::c_int| {
            crate::copy::openat2_resolving(root, &place, flags | libc::O_PATH, 0, resolve)
        };
        match open(libc::O_DIRECTORY) {
            Ok(_) => LinkPointsTo::Directory,
            Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => match open(0) {
                Ok(_) => LinkPointsTo::NotADirectory,
                Err(_) => LinkPointsTo::NotKnown,
            },
            Err(_) => LinkPointsTo::NotKnown,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, parent_rel, target);
        LinkPointsTo::NotKnown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_link(target: &[u8]) -> FileHeader {
        header("l".into(), None, target.to_vec(), LinkPointsTo::NotKnown)
    }

    /// A link's entry carries its target as bytes and nothing of a file's;
    /// every breach of that is refused, each by itself.
    #[test]
    fn a_link_entry_holds_its_target_and_nothing_else() {
        let link = a_link(b"to/\xff");
        assert!(crate::entry_kind::is_link(&link));
        assert_eq!(
            target_of(&link).map(|l| l.target.as_slice()),
            Some(&b"to/\xff"[..])
        );
        assert_eq!(breach(&link), None);
        assert_eq!((link.size, link.mtime_seconds, link.permissions), (0, 0, 0));

        let mut breaches: Vec<(&str, FileHeader)> = Vec::new();
        let mut empty = a_link(b"x");
        empty.link.as_mut().unwrap().target.clear();
        breaches.push(("an empty target", empty));
        breaches.push(("a NUL in its target", a_link(b"a\0b")));
        let mut none = a_link(b"x");
        none.link = None;
        breaches.push(("no target at all", none));
        let mut unknown_family = a_link(b"x");
        unknown_family.link.as_mut().unwrap().family = LinkFamily::Unspecified as i32;
        breaches.push(("an unspecified family", unknown_family));
        let mut no_such_family = a_link(b"x");
        no_such_family.link.as_mut().unwrap().family = 7;
        breaches.push(("a family the contract does not have", no_such_family));
        let mut no_such_kind = a_link(b"x");
        no_such_kind.link.as_mut().unwrap().points_to = 9;
        breaches.push(("a target kind the contract does not have", no_such_kind));
        for (what, metadata) in [
            (
                "a size",
                FileHeader {
                    size: 3,
                    ..a_link(b"x")
                },
            ),
            (
                "a time",
                FileHeader {
                    mtime_seconds: 5,
                    ..a_link(b"x")
                },
            ),
            (
                "a mode",
                FileHeader {
                    permissions: 0o644,
                    ..a_link(b"x")
                },
            ),
            (
                "a checksum",
                FileHeader {
                    checksum: vec![1; 32],
                    ..a_link(b"x")
                },
            ),
            (
                "Windows metadata",
                FileHeader {
                    windows_metadata: Some(crate::generated::WindowsFileMetadata::default()),
                    ..a_link(b"x")
                },
            ),
        ] {
            breaches.push((what, metadata));
        }
        let mut file_with_a_target = a_link(b"x");
        file_with_a_target.kind = crate::generated::ManifestEntryKind::File as i32;
        breaches.push(("a file carrying a link's target", file_with_a_target));
        for (what, entry) in breaches {
            assert!(breach(&entry).is_some(), "{what} is refused: {entry:?}");
        }
        // An entry of no link, carrying none, is no breach of this kind.
        assert_eq!(breach(&FileHeader::default()), None);
    }

    /// TREE_FIDELITY D12: links are made on Linux, and on no other system
    /// yet — each answered here, wherever this runs.
    #[test]
    fn links_are_made_on_linux_and_refused_elsewhere_in_a_kind_of_their_own() {
        assert_eq!(refused_on(System::Linux), None);
        for system in [System::MacOs, System::Windows, System::OtherUnix] {
            assert_eq!(
                refused_on(system),
                Some(LinkFailure::NotOnThisSystem),
                "{system:?}"
            );
        }
        assert_eq!(system_refuses(), refused_on(System::here()));
    }

    /// TREE_FIDELITY D6: within one family the target is made byte for byte;
    /// a target of the other family is not made, in its own kind.
    #[test]
    fn a_target_of_the_other_family_is_not_made_in_a_kind_of_its_own() {
        let ours = a_link(b"a\\b/\xfe");
        let mut theirs = ours.clone();
        theirs.link.as_mut().unwrap().family = match family_here() {
            LinkFamily::Unix => LinkFamily::Windows as i32,
            _ => LinkFamily::Unix as i32,
        };
        match system_refuses() {
            None => {
                assert_eq!(made_here(target_of(&ours).unwrap()), Ok(&b"a\\b/\xfe"[..]));
                assert_eq!(
                    made_here(target_of(&theirs).unwrap()),
                    Err(LinkFailure::OtherFamily)
                );
            }
            Some(refused) => {
                assert_eq!(made_here(target_of(&ours).unwrap()), Err(refused));
            }
        }
    }
}
