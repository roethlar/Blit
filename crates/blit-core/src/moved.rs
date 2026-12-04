//! What a move's session sent, kept by the end that sent it (cr-uv3-1,
//! cr-uv4-1, `docs/plan/UTILITY_VERBS_LOCAL_PARITY.md`).
//!
//! A move from a daemon copies, and then asks the daemon to remove the
//! source. That removal was a recursive `rm` of whatever stood at the
//! source by then — so a link, which a transfer does not carry, went with
//! the files that were copied, and so would a file that arrived after the
//! source had been read. Nothing tied the removal to the transfer.
//!
//! The end that is read from keeps an ACCOUNT of the files a session put
//! on its manifest, when the session was opened as one whose source will
//! be removed, and hands the other end a TICKET for it. The removal
//! presents the tickets of the move's sessions, and takes a file only if
//! one of those accounts holds it.
//!
//! An account holds a file as THE FILE IT WAS ([`Version`]): its size, the
//! time it was last written to the nanosecond, and — where the system
//! keeps them — the time it was last changed in any way and which file it
//! is. The removal finds that again, whole, or leaves the file (cr-uv4-1:
//! held by its size and whole second, a file rewritten with as many bytes
//! within the same second passed for the one that was sent).
//!
//! And the file it was is the file THE WALK SAW ([`Sightings`],
//! cr-uv5-2): the look its size and time on the manifest came from,
//! before a byte of it was read or hashed. Whatever is done to it after
//! that look, whenever, the removal finds another file.
//!
//! An account is for ONE PLACE — the path its session read — and answers
//! a removal of that path alone.
//!
//! And an account answers nothing until the session it was written in has
//! ENDED WELL: the end that received says what did not land, those paths
//! are struck from the account, and only then is it [`confirm`]ed. The
//! ticket is given when the manifest is complete, before a byte of any
//! file has gone; a session that faults, is cancelled, or ends without
//! that word leaves an account no removal can use.
//!
//! An account is a sorted list of 128-bit digests, held in this process: a
//! daemon that restarts forgets them, and the removal is then refused
//! whole, with the source as it was.
//!
//! local-move-loses-uncarried: and a move whose source is ON THIS MACHINE
//! — to this machine, or to a daemon — is held to the same account. Its
//! source end is this process: the session it runs keeps the account
//! here, hands the ticket back with the summary it returns, and the
//! removal ([`crate::admin::rm::delete_local_path`]) takes what the
//! account holds and nothing else, by [`why_it_stays`] — the rule, and
//! the words, a daemon's removal uses. It was a recursive removal of the
//! whole source: every link, special file and empty directory in it went
//! with the files that were copied, and the move ended well.
//!
//! cr-r46-1: and a DIRECTORY goes only where the destination is known to
//! have its counterpart. TREE_FIDELITY D11 (slice 3): a transfer carries
//! directories — each one it carries is on its manifest — so an account
//! holds, of the directories its walk read, those its session carried, and
//! confirms them as it confirms a file: struck when the destination says
//! one did not land ([`confirm`]). One the session did not carry stays and
//! is said ([`Stays::NotCarried`]); a removal takes a directory only while
//! it is empty, and never by a removal that descends. Before directories
//! were carried, an account held those on the way to a file that landed,
//! and an empty one stayed at the source alone; before cr-r46-1, every
//! directory the walk read was held, and a move left an empty one at
//! neither end, exit 0.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A ticket is this many bytes.
pub const TICKET_BYTES: usize = 16;

/// How long an account is kept: a move's retries, with their waits, end
/// well inside it.
const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// What a process keeps of moves, at most (cr-uv4-5).
#[derive(Debug, Clone, Copy)]
struct Bounds {
    /// The files all kept accounts hold between them. Past it the oldest
    /// account goes, and a removal that presents its ticket is refused.
    /// An account that by itself holds more is not kept at all.
    files: usize,
    /// The accounts kept, however few files each holds: a ticket costs
    /// something even for a session that sent nothing.
    accounts: usize,
}

/// 64 million files — two gibibytes of digests while their sessions are
/// open, one once they have ended — in at most 4,096 accounts.
const BOUNDS: Bounds = Bounds {
    files: 64 * 1024 * 1024,
    accounts: 4096,
};

/// A file as it stood when it was looked at: what a removal must find
/// again, unchanged, to take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub size: u64,
    /// When it was last written: nanoseconds since 1970 (before it, less
    /// than none), as the filesystem keeps it.
    pub mtime_nanos: i128,
    /// When it was last changed in any way — written, renamed over, its
    /// attributes set — where the system keeps that (Unix); 0 elsewhere.
    /// No program sets this one: it moves with every change.
    pub ctime_nanos: i128,
    /// Which file it is, where the system says (Unix: its device and its
    /// number there); 0 elsewhere.
    pub device: u64,
    pub inode: u64,
}

impl Version {
    /// TREE_FIDELITY D2 (slice 2): the version a walk's look found
    /// ([`crate::enumeration::EntryMetadata`]) — the same, fact for fact,
    /// as [`Self::of`] the `Metadata` of the same look.
    pub fn of_entry(metadata: &crate::enumeration::EntryMetadata) -> Self {
        let mtime_nanos = metadata.modified().map_or(0, crate::find::nanos_of);
        #[cfg(unix)]
        {
            Self {
                size: metadata.len(),
                mtime_nanos,
                ctime_nanos: i128::from(metadata.ctime()) * 1_000_000_000
                    + i128::from(metadata.ctime_nsec()),
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                size: metadata.len(),
                mtime_nanos,
                ctime_nanos: 0,
                device: 0,
                inode: 0,
            }
        }
    }

    /// The version `metadata` describes — the entry itself, never what a
    /// link points to.
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        let mtime_nanos = metadata.modified().map_or(0, crate::find::nanos_of);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                size: metadata.len(),
                mtime_nanos,
                ctime_nanos: i128::from(metadata.ctime()) * 1_000_000_000
                    + i128::from(metadata.ctime_nsec()),
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                size: metadata.len(),
                mtime_nanos,
                ctime_nanos: 0,
                device: 0,
                inode: 0,
            }
        }
    }
}

fn first_sixteen(hasher: &blake3::Hasher) -> u128 {
    let mut first = [0u8; 16];
    first.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    u128::from_le_bytes(first)
}

fn path_digest(path: &[u8]) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"path");
    hasher.update(path);
    first_sixteen(&hasher)
}

/// cr-uv7-1, cr-uv8-1: the digest of what `file` holds — read through
/// that descriptor, AS THE FILE `version` IS: that file (Unix: its device
/// and its number there), unchanged. Anything else is an error, and
/// nothing is known of what it holds.
///
/// The descriptor is looked at before a byte of it is read (cr-uv9-2):
/// another file, or this one changed already, is not read at all — not
/// for as long as the file that was seen. No more than `version.size`
/// bytes are read, and once they have been it is looked at again: the
/// time a file was last changed (Unix) moves with every change to it, and
/// no program sets it, so a descriptor that is the version once read was
/// that file, unchanged, to the end of the read — written to anywhere
/// meanwhile, a part already read included, it is not.
pub fn content_of(file: &std::fs::File, version: &Version) -> std::io::Result<[u8; 32]> {
    use std::io::Read as _;
    let as_seen = || -> std::io::Result<()> {
        if Version::of(&file.metadata()?) == *version {
            Ok(())
        } else {
            Err(std::io::Error::other(
                "not the file that was seen: another file, or changed since",
            ))
        }
    };
    as_seen()?;
    while_content_is_read(version, "reading", 0);
    let mut hasher = blake3::Hasher::new();
    let read = std::io::copy(&mut file.take(version.size), &mut hasher)?;
    while_content_is_read(version, "read", read);
    if read != version.size {
        return Err(std::io::Error::other(
            "not the file that was seen: it holds less than it did",
        ));
    }
    as_seen()?;
    Ok(*hasher.finalize().as_bytes())
}

/// A moment in a read of what a file holds, for a test to change the file
/// in: `stage` says which, `read` how many bytes have been read.
fn while_content_is_read(_version: &Version, _stage: &'static str, _read: u64) {
    #[cfg(test)]
    {
        let hooks: Vec<ContentReadHook> = WHILE_CONTENT_IS_READ_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(file, _)| *file == (_version.device, _version.inode))
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_stage, _read);
        }
    }
}

#[cfg(test)]
pub(crate) type ContentReadHook = Arc<dyn Fn(&'static str, u64) + Send + Sync>;

/// Tests' hooks on a read of what a file holds, by the file it is read as
/// (its device and its number).
#[cfg(test)]
pub(crate) static WHILE_CONTENT_IS_READ_HOOKS: Mutex<Vec<((u64, u64), ContentReadHook)>> =
    Mutex::new(Vec::new());

fn content_digest(path: &[u8], content: &[u8; 32]) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"content");
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path);
    hasher.update(content);
    first_sixteen(&hasher)
}

/// A directory by its path and WHICH directory it is (Unix: its device
/// and its number there; 0 and 0 elsewhere, where the path alone answers).
/// Not its size or its times: taking what is in a directory changes both.
fn directory_digest(path: &[u8], version: &Version) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"directory");
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path);
    hasher.update(&version.device.to_le_bytes());
    hasher.update(&version.inode.to_le_bytes());
    first_sixteen(&hasher)
}

fn digest(path: &[u8], version: &Version) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path);
    hasher.update(&version.size.to_le_bytes());
    hasher.update(&version.mtime_nanos.to_le_bytes());
    hasher.update(&version.ctime_nanos.to_le_bytes());
    hasher.update(&version.device.to_le_bytes());
    hasher.update(&version.inode.to_le_bytes());
    first_sixteen(&hasher)
}

/// A path with nothing after its last name and no `.` in it: two
/// spellings of one place compare equal. Nothing is resolved.
fn place(path: &Path) -> PathBuf {
    path.components().collect()
}

/// cr-r46-1: the directory a path below the source is in — its digest, as
/// [`path_digest`] makes one of the path up to its last `/`, the source's
/// own (the empty path) for a name at the top — or `None` for the source
/// itself, which is in nothing the account holds.
fn above(path: &[u8]) -> Option<u128> {
    if path.is_empty() {
        return None;
    }
    Some(path_digest(
        match path.iter().rposition(|&byte| byte == b'/') {
            Some(separator) => &path[..separator],
            None => b"",
        },
    ))
}

/// One file a session put on its manifest, as an account holds it until
/// its session ends.
#[derive(Debug, Clone, Copy)]
struct Sent {
    /// Its path's digest, to strike it by.
    name: u128,
    /// The digest of the path with its version: what the account holds.
    whole: u128,
    /// cr-r46-1: the directory it is in ([`above`]), which its landing
    /// shows the destination to have.
    above: Option<u128>,
    /// TREE_FIDELITY D3, D11 (`tf-5e`): a link, held with its target — what
    /// the source's own path was read as, where it is the source itself.
    link: bool,
}

/// One directory as a walk read it ([`directory_sighting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectorySighting {
    /// Its path's digest.
    place: u128,
    /// The directory it is in ([`above`]); `None` for the source itself.
    above: Option<u128>,
    /// Its path and which directory it is ([`directory_digest`]).
    whole: u128,
    /// TREE_FIDELITY D11 (slice 3): the session put it on its manifest — it
    /// was carried ([`Sightings::account`]).
    listed: bool,
}

/// What a session's walk found at the source's own path (cr-r46-7): what
/// the removal must find there again for it to be the source that was
/// read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootRead {
    Directory,
    File,
    /// TREE_FIDELITY D3 (`tf-5e`): the source is one link, typed as itself.
    Link,
}

/// One file as a walk saw it ([`sighting`]), for [`Sightings::publish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sighting {
    name: u128,
    whole: u128,
    above: Option<u128>,
    /// A link's ([`link_sighting`]).
    link: bool,
}

/// One session's account, as it is written.
#[derive(Debug)]
pub struct Account {
    root: PathBuf,
    /// Each file, as the walk saw it.
    sent: Vec<Sent>,
    /// cr-uv7-1: and for a file with several names, its path's digest and
    /// the digest of the path with the file's CONTENT, as the walk read it.
    contents: Vec<(u128, u128)>,
    /// local-move-loses-uncarried: each directory the walk read, by its
    /// path and which directory it is ([`directory_sighting`]). The
    /// removal empties no other: one put at the source since stays.
    /// cr-r46-1: and of these it takes only those the destination is known
    /// to have — on the way to a file that landed ([`confirm`]).
    directories: Vec<DirectorySighting>,
}

impl Account {
    /// An account of what a session read from `root` — the path the
    /// session was opened on, on this machine.
    pub fn of(root: &Path) -> Self {
        Self {
            root: place(root),
            sent: Vec::new(),
            contents: Vec::new(),
            directories: Vec::new(),
        }
    }

    /// local-move-loses-uncarried: a directory the session's walk read —
    /// its path below the source, as [`Account::record`] takes one (empty
    /// for the source itself), as it stood. TREE_FIDELITY D11 (slice 3):
    /// `carried`, when the session put it on its manifest.
    pub fn record_directory(&mut self, path: &[u8], version: &Version, carried: bool) {
        let mut sighting = directory_sighting(path, version);
        sighting.listed = carried;
        self.directories.push(sighting);
    }

    /// What is held, files and directories: what the bounds count.
    fn weight(&self) -> usize {
        self.sent.len() + self.directories.len()
    }

    /// cr-uv7-1: what a file the session put on its manifest held, read
    /// as the walk saw it — kept for a file with several names, whose later
    /// names a removal can take only by its content.
    pub fn record_content(&mut self, path: &[u8], content: &[u8; 32]) {
        self.contents
            .push((path_digest(path), content_digest(path, content)));
    }

    /// A file the session put on its manifest: its path below the source
    /// (`/` between names, the exact bytes of a name that is not text;
    /// empty for a source that is itself the file), as it stood.
    pub fn record(&mut self, path: &[u8], version: &Version) {
        let seen = sighting(path, version);
        self.sent.push(Sent {
            name: seen.name,
            whole: seen.whole,
            above: seen.above,
            link: false,
        });
    }

    pub fn len(&self) -> usize {
        self.sent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }
}

/// What a walk saw of the files it put on a manifest, each AS THE WALK'S
/// OWN LOOK FOUND IT (cr-uv5-2) — the look its size and its time on the
/// manifest were taken from, before anything of the file was read: not
/// its bytes, not its checksum.
///
/// A move's account is written from these. It was written from a second
/// look, at the manifest's end, which took any file still of the size and
/// the second the manifest wrote: a file rewritten after it had been read
/// or hashed — as many bytes, within that second — went into the account
/// as rewritten, and the removal took bytes that had been sent to nobody.
/// Held as the first look found it, a file changed in any way since is
/// another file to the removal, whenever the change came.
///
/// ONE WALK'S (cr-uv6-4): a scan that records them makes its own, and
/// hands it back with the scan (`SourceScan::sightings`). They were kept
/// on the source, which more than one scan can share: a second walk
/// cleared the first one's record, or wrote over it, and one move's
/// account could then hold a file as ANOTHER walk had seen it.
#[derive(Debug, Default)]
pub struct Sightings {
    /// By a name's digest: the digest of the name with the file as seen,
    /// and the directory it is in — and (`tf-5e`) whether it is a link.
    seen: Mutex<HashMap<u128, (u128, Option<u128>, bool)>>,
    /// cr-uv7-1: by a name's digest, the digest of the name with what the
    /// file held — for a file with several names.
    contents: Mutex<HashMap<u128, u128>>,
    /// local-move-loses-uncarried: every directory the walk read, each as
    /// [`directory_sighting`] makes one. No manifest lists a directory;
    /// cr-r46-1: an account takes of them those its landed files show the
    /// destination to have ([`confirm`]).
    directories: Mutex<Vec<DirectorySighting>>,
}

impl Sightings {
    /// Everything recorded, in an order of its own (for the guards).
    #[cfg(all(test, unix))]
    #[allow(clippy::type_complexity)]
    pub(crate) fn recorded(
        &self,
    ) -> (
        Vec<(u128, (u128, Option<u128>))>,
        Vec<(u128, u128)>,
        Vec<DirectorySighting>,
    ) {
        let mut seen: Vec<_> = self
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(name, (whole, above, _))| (*name, (*whole, *above)))
            .collect();
        seen.sort();
        let mut contents: Vec<_> = self
            .contents
            .lock()
            .unwrap()
            .iter()
            .map(|(name, content)| (*name, *content))
            .collect();
        contents.sort();
        let directories = self.directories.lock().unwrap().clone();
        (seen, contents, directories)
    }

    /// local-move-loses-uncarried: the directories a walk read.
    pub fn publish_directories(&self, directories: Vec<DirectorySighting>) {
        self.directories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(directories);
    }

    /// What a walk saw, each as [`sighting`] makes one.
    pub fn publish(&self, seen: Vec<Sighting>) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(
                seen.into_iter()
                    .map(|seen| (seen.name, (seen.whole, seen.above, seen.link))),
            );
    }

    /// The account of the files a session put on its manifest from `root`
    /// — `listed`, each by its [`name_key`] — every one as the walk saw
    /// it. A file the walk saw and the manifest does not list is not in
    /// it, and neither is a name the walk recorded nothing for: both stay
    /// where they are. TREE_FIDELITY D11 (slice 3): every directory the
    /// walk read is in it, and those `listed` — the directories the session
    /// carried — are known as carried.
    pub fn account(&self, root: &Path, listed: &[u128]) -> Account {
        let carried: HashSet<u128> = listed.iter().copied().collect();
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Account {
            root: place(root),
            sent: listed
                .iter()
                .filter_map(|name| {
                    seen.get(name).map(|&(whole, above, link)| Sent {
                        name: *name,
                        whole,
                        above,
                        link,
                    })
                })
                .collect(),
            contents: listed
                .iter()
                .filter_map(|name| contents.get(name).map(|whole| (*name, *whole)))
                .collect(),
            directories: self
                .directories
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|directory| DirectorySighting {
                    listed: carried.contains(&directory.place),
                    ..*directory
                })
                .collect(),
        }
    }

    /// cr-uv7-1: what a walk read of files with several names, each as
    /// [`content_sighting`] makes one.
    pub fn publish_contents(&self, contents: Vec<(u128, u128)>) {
        self.contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(contents);
    }
}

/// local-move-loses-uncarried: one directory as a walk read it, for
/// [`Sightings::publish_directories`]: its path below the source, as
/// [`Account::record`] takes one (empty for the source itself), and the
/// directory — which one it is, not its size or its times.
pub fn directory_sighting(path: &[u8], version: &Version) -> DirectorySighting {
    DirectorySighting {
        place: path_digest(path),
        above: above(path),
        whole: directory_digest(path, version),
        listed: false,
    }
}

/// cr-uv7-1: what a walk read of one file with several names, for
/// [`Sightings::publish_contents`].
pub fn content_sighting(path: &[u8], content: &[u8; 32]) -> (u128, u128) {
    (path_digest(path), content_digest(path, content))
}

/// One file as a walk saw it, for [`Sightings::publish`]: its path below
/// the source, as [`Account::record`] takes one, and the file.
pub fn sighting(path: &[u8], version: &Version) -> Sighting {
    Sighting {
        name: path_digest(path),
        whole: digest(path, version),
        above: above(path),
        link: false,
    }
}

/// What a file on a manifest is listed by, for [`Sightings::account`]:
/// its path below the source, as [`Account::record`] takes one.
pub fn name_key(path: &[u8]) -> u128 {
    path_digest(path)
}

/// TREE_FIDELITY D11 (slice 5): what a link holds, digested — the target's
/// bytes, as the link was read in the directory that holds it.
pub fn link_target_digest(target: &[u8]) -> [u8; 32] {
    *blake3::hash(target).as_bytes()
}

/// TREE_FIDELITY D11 (slice 5): the digest of a link's path with what it
/// holds — of its own kind, so that no file's is ever one.
fn link_digest(path: &[u8], target: &[u8; 32]) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"blit-move-link\0");
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path);
    hasher.update(target);
    first_sixteen(&hasher)
}

/// TREE_FIDELITY D11 (slice 5): one link as a walk read it, for
/// [`Sightings::publish`]: its path below the source, as
/// [`Account::record`] takes one, and the target it holds. An account
/// holds it so; the removal takes the link only while it still holds that
/// target ([`Closed::holds_link`]).
pub fn link_sighting(path: &[u8], target: &[u8]) -> Sighting {
    Sighting {
        name: path_digest(path),
        whole: link_digest(path, &link_target_digest(target)),
        above: above(path),
        link: true,
    }
}

/// A session's account, closed: the session ended well, and what did not
/// land has been struck from it.
#[derive(Debug)]
pub struct Closed {
    root: PathBuf,
    sent: Vec<u128>,
    contents: Vec<u128>,
    /// cr-r46-1: the directories the walk read that the destination is
    /// known to have — on the way to a file that landed.
    directories: Vec<u128>,
    /// And those it read that the destination is not known to have.
    not_carried: Vec<u128>,
    /// cr-r46-7: what the walk found at the source's path — a directory,
    /// a file, or (an account written by hand) nothing said.
    root_read: Option<RootRead>,
}

impl Closed {
    /// local-move-loses-uncarried: whether the session's walk read this
    /// directory: this path, as this directory. One put there since — new,
    /// or in place of the one that was read — is another. cr-r46-1: and
    /// whether the destination is known to have its counterpart: one on
    /// the way to a file that landed. One the walk read that is not is
    /// [`Closed::read_directory`] alone.
    pub fn holds_directory(&self, path: &[u8], version: &Version) -> bool {
        self.directories
            .binary_search(&directory_digest(path, version))
            .is_ok()
    }

    /// cr-r46-1: whether the session's walk read this directory — this
    /// path, as this directory — whether or not the destination is known
    /// to have it.
    pub fn read_directory(&self, path: &[u8], version: &Version) -> bool {
        let read = directory_digest(path, version);
        self.directories.binary_search(&read).is_ok()
            || self.not_carried.binary_search(&read).is_ok()
    }

    /// The place this account is of: the path its session read.
    pub fn is_of(&self, root: &Path) -> bool {
        self.root == place(root)
    }

    /// Whether the session sent this file: this path, as this version. A
    /// file written to since, or put there since, is another.
    pub fn holds(&self, path: &[u8], version: &Version) -> bool {
        self.sent.binary_search(&digest(path, version)).is_ok()
    }

    /// TREE_FIDELITY D11 (slice 5): whether the session sent the link at
    /// this path holding this target ([`link_target_digest`]). One that
    /// holds another since, or was put there since, is another.
    pub fn holds_link(&self, path: &[u8], target: &[u8; 32]) -> bool {
        self.sent.binary_search(&link_digest(path, target)).is_ok()
    }

    /// cr-uv7-1: whether the session sent this path holding exactly this
    /// content — asked of a later name of a file with several, which no
    /// look at the file can tell from one rewritten in place.
    pub fn holds_content(&self, path: &[u8], content: &[u8; 32]) -> bool {
        self.contents
            .binary_search(&content_digest(path, content))
            .is_ok()
    }

    pub fn len(&self) -> usize {
        self.sent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }
}

enum State {
    /// Written, and its session not yet ended: it answers nothing.
    Open(Account),
    Confirmed(Arc<Closed>),
}

impl State {
    fn len(&self) -> usize {
        match self {
            Self::Open(account) => account.weight(),
            Self::Confirmed(account) => {
                account.len() + account.directories.len() + account.not_carried.len()
            }
        }
    }
}

struct Kept {
    state: State,
    since: Instant,
    /// The order accounts were kept in: the least is the oldest.
    order: u64,
}

fn kept() -> &'static Mutex<HashMap<[u8; TICKET_BYTES], Kept>> {
    static KEPT: OnceLock<Mutex<HashMap<[u8; TICKET_BYTES], Kept>>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
}

/// A ticket nothing else in this process has: the standard library's
/// per-process random keys, a count and the clock, digested.
fn new_ticket() -> [u8; TICKET_BYTES] {
    use std::hash::{BuildHasher, Hasher};
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut hasher = blake3::Hasher::new();
    for _ in 0..2 {
        hasher.update(
            &std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish()
                .to_le_bytes(),
        );
    }
    hasher.update(
        &COUNT
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_le_bytes(),
    );
    hasher.update(
        &std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
            .to_le_bytes(),
    );
    let mut ticket = [0u8; TICKET_BYTES];
    ticket.copy_from_slice(&hasher.finalize().as_bytes()[..TICKET_BYTES]);
    ticket
}

/// Keep a session's account, and give the ticket that asks for it — or
/// no ticket (an empty one) for an account that by itself holds more
/// files than this process keeps: the move that asked for it then removes
/// nothing, and says that it was given no account. A kept account answers
/// nothing until it is [`confirm`]ed.
pub fn keep(account: Account) -> Vec<u8> {
    let mut kept = kept()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match keep_within(&mut kept, account, BOUNDS) {
        Some(ticket) => ticket.to_vec(),
        None => Vec::new(),
    }
}

/// [`keep`], among `kept` and within `bounds` (cr-uv4-5). An account
/// that is too large by itself is refused BEFORE anything is made room
/// for it: it used to push every older account out and then be kept
/// whole. Otherwise accounts kept too long go first, then the oldest
/// while there would be more files or more accounts than the bounds
/// allow.
fn keep_within(
    kept: &mut HashMap<[u8; TICKET_BYTES], Kept>,
    account: Account,
    bounds: Bounds,
) -> Option<[u8; TICKET_BYTES]> {
    if account.weight() > bounds.files {
        log::warn!(
            "a move's account of {} files and directories is more than this process keeps ({}): \
             no ticket is given for it, and the move will remove nothing",
            account.weight(),
            bounds.files
        );
        return None;
    }
    kept.retain(|_, held| held.since.elapsed() < KEPT_FOR);
    let mut files: usize = kept.values().map(|held| held.state.len()).sum();
    while !kept.is_empty()
        && (files + account.weight() > bounds.files || kept.len() >= bounds.accounts)
    {
        let oldest = *kept
            .iter()
            .min_by_key(|(_, held)| held.order)
            .map(|(ticket, _)| ticket)
            .expect("not empty");
        files -= kept.remove(&oldest).map_or(0, |held| held.state.len());
    }
    static ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ticket = new_ticket();
    kept.insert(
        ticket,
        Kept {
            state: State::Open(account),
            since: Instant::now(),
            order: ORDER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        },
    );
    Some(ticket)
}

/// The session the account under `ticket` was written in has ended well,
/// and `not_landed` are the paths the receiving end says it does not hold
/// — each as the account was told it (the exact bytes of a name that is
/// not text). They are struck from the account, and from now on it
/// answers a removal. A ticket nothing answers to, or one confirmed
/// already, is left as it is.
pub fn confirm(ticket: &[u8], not_landed: &[Vec<u8>]) {
    let Ok(ticket) = <[u8; TICKET_BYTES]>::try_from(ticket) else {
        return;
    };
    let mut kept = kept()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(held) = kept.get_mut(&ticket) else {
        return;
    };
    let State::Open(account) = &mut held.state else {
        return;
    };
    let struck: HashSet<u128> = not_landed.iter().map(|path| path_digest(path)).collect();
    // cr-r46-7: what stood at the source's own path, whether or not it
    // landed: the source itself is in no directory of the account's.
    // TREE_FIDELITY D3 (`tf-5e`): a source that is one link was read as one.
    let root_read = if account
        .directories
        .iter()
        .any(|directory| directory.above.is_none())
    {
        Some(RootRead::Directory)
    } else {
        account
            .sent
            .iter()
            .find(|sent| sent.above.is_none())
            .map(|root| {
                if root.link {
                    RootRead::Link
                } else {
                    RootRead::File
                }
            })
    };
    let sorted = |mut kept: Vec<u128>| {
        kept.sort_unstable();
        kept.dedup();
        kept
    };
    let landed: Vec<Sent> = std::mem::take(&mut account.sent)
        .into_iter()
        .filter(|sent| !struck.contains(&sent.name))
        .collect();
    let contents = sorted(
        std::mem::take(&mut account.contents)
            .into_iter()
            .filter(|(path, _)| !struck.contains(path))
            .map(|(_, whole)| whole)
            .collect(),
    );
    let (directories, not_carried) =
        carried_directories(&struck, std::mem::take(&mut account.directories));
    held.state = State::Confirmed(Arc::new(Closed {
        root: std::mem::take(&mut account.root),
        sent: sorted(landed.iter().map(|sent| sent.whole).collect()),
        contents,
        directories: sorted(directories),
        not_carried: sorted(not_carried),
        root_read,
    }));
}

/// TREE_FIDELITY D11 (slice 3): of the directories a walk `read`, those the
/// destination is known to have, and the rest — each by its path and which
/// directory it is. A directory the session carried is on its manifest
/// (`listed`), and the destination has it unless it is among the paths the
/// destination says did not land (`struck`): those go once the removal has
/// emptied them. One the session did not carry — the run did not select
/// it, or it could not be read whole — and one whose entry failed, stay.
///
/// cr-r46-1 took, before directories were carried, those on the way down to
/// a file that landed — the destination made them as its parents — and an
/// empty one stayed, at the source alone.
fn carried_directories(
    struck: &HashSet<u128>,
    read: Vec<DirectorySighting>,
) -> (Vec<u128>, Vec<u128>) {
    let (carried, not_carried): (Vec<DirectorySighting>, Vec<DirectorySighting>) = read
        .into_iter()
        .partition(|directory| directory.listed && !struck.contains(&directory.place));
    (
        carried.iter().map(|directory| directory.whole).collect(),
        not_carried
            .iter()
            .map(|directory| directory.whole)
            .collect(),
    )
}

/// The account under `ticket` is to answer nothing, ever: its session
/// ended without a whole word on what landed.
pub fn forget(ticket: &[u8]) {
    let Ok(ticket) = <[u8; TICKET_BYTES]>::try_from(ticket) else {
        return;
    };
    kept()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&ticket);
}

/// Whether these tickets are all known here and at least one of their
/// sessions has not ended yet: an answer may come, if it is waited for. A
/// ticket nothing answers to is never worth the wait.
pub fn pending(tickets: &[Vec<u8>]) -> bool {
    let kept = kept()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut open = false;
    for ticket in tickets {
        let Ok(ticket) = <[u8; TICKET_BYTES]>::try_from(ticket.as_slice()) else {
            return false;
        };
        match kept.get(&ticket) {
            Some(held) => open |= matches!(held.state, State::Open(_)),
            None => return false,
        }
    }
    open
}

/// The accounts these tickets ask for: every one of them, confirmed, or
/// `None` when any is not held or its session has not ended well — never
/// some. They stay kept: a removal that was cut short may be asked again.
pub fn held(tickets: &[Vec<u8>]) -> Option<Vec<Arc<Closed>>> {
    let kept = kept()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tickets
        .iter()
        .map(|ticket| {
            let ticket: [u8; TICKET_BYTES] = ticket.as_slice().try_into().ok()?;
            let held = kept.get(&ticket)?;
            match &held.state {
                State::Confirmed(account) if held.since.elapsed() < KEPT_FOR => {
                    Some(Arc::clone(account))
                }
                _ => None,
            }
        })
        .collect()
}

/// Why a move's removal leaves a symbolic link where it is. TREE_FIDELITY
/// slice 5 (D11): a Unix source carries its links, and its account holds
/// each with the target it held when it was read: the removal takes one
/// only while it holds that target still. A Windows source does not carry
/// them yet.
#[cfg(unix)]
pub const A_LINK_STAYS: &str =
    "it is not a symbolic link the move sent: it is new, or holds another target since it was read";
/// Why a move's removal leaves a symbolic link where it is.
#[cfg(not(unix))]
pub const A_LINK_STAYS: &str = "it is a symbolic link, which a move does not carry";
/// Why it leaves what is neither a file, a directory nor a link: a FIFO,
/// a socket, a device.
pub const NOT_A_FILE_STAYS: &str =
    "it is neither a file, a directory nor a link, and a move carries only those";
/// Why it leaves a file no account holds as it now stands.
pub const NOT_SENT_STAYS: &str =
    "it is not a file the move sent: it is new, or has changed since it was read";
/// local-move-loses-uncarried: why it leaves a directory, empty by then,
/// that the move's walk did not read.
pub const NOT_READ_DIRECTORY_STAYS: &str =
    "it is not a directory the move read: it is new, or was put in place of one, since the \
     source was read";
/// cr-r46-1, TREE_FIDELITY D11: why it leaves a directory the move read
/// whose counterpart the destination is not known to have: the move did
/// not carry it.
pub const NOT_CARRIED_DIRECTORY_STAYS: &str = "it is a directory the move did not carry";
/// cr-r46-7: why it leaves the source itself when what stands at its path
/// is not what the move read there: a file where a directory was read, a
/// link, another directory.
pub const REPLACED_SOURCE_STAYS: &str =
    "it is not the source the move read: something else was put in its place since";
/// A move's removal of a path no account it is given is of (cr-uv4-1).
pub const NOT_THE_PATH_THAT_WAS_SENT: &str =
    "the account of what was sent is of another path: nothing here was sent by that transfer";

/// Why a move's removal leaves an entry where it is — a kind of its own
/// for each reason, carried as the error itself, so that what it is is
/// told by its kind and never by its words (D-2026-11-24-1); the words
/// are for people ([`Stays::words`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stays {
    /// A symbolic link no account holds as it now stands — on Windows, any
    /// link: no transfer from there carries one ([`A_LINK_STAYS`]).
    Link,
    /// Neither a file, a directory nor a link ([`NOT_A_FILE_STAYS`]).
    NotAFile,
    /// A file no account holds as it now stands ([`NOT_SENT_STAYS`]).
    NotSent,
    /// A directory the walk did not read ([`NOT_READ_DIRECTORY_STAYS`]).
    NotRead,
    /// cr-r46-1: a directory the walk read whose counterpart the
    /// destination is not known to have ([`NOT_CARRIED_DIRECTORY_STAYS`]).
    NotCarried,
    /// cr-r46-7: the source itself, when what stands at its path is not
    /// what the walk read there ([`REPLACED_SOURCE_STAYS`]).
    Replaced,
}

impl Stays {
    /// What is said of an entry that stays for this reason.
    pub fn words(self) -> &'static str {
        match self {
            Self::Link => A_LINK_STAYS,
            Self::NotAFile => NOT_A_FILE_STAYS,
            Self::NotSent => NOT_SENT_STAYS,
            Self::NotRead => NOT_READ_DIRECTORY_STAYS,
            Self::NotCarried => NOT_CARRIED_DIRECTORY_STAYS,
            Self::Replaced => REPLACED_SOURCE_STAYS,
        }
    }

    /// The reason `error` gives, when it is a move's removal's reason for
    /// leaving an entry.
    pub fn of(error: &std::io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }
}

impl std::fmt::Display for Stays {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.words())
    }
}

impl std::error::Error for Stays {}

impl From<Stays> for std::io::Error {
    fn from(stays: Stays) -> Self {
        std::io::Error::other(stays)
    }
}

/// Why an entry a move's removal meets STAYS — `None` lets it go
/// (cr-uv3-1). `accounts` are the confirmed accounts of the move's
/// sessions, each of the path being removed; `relative_path` is the entry
/// below that path (empty for the path itself), and `met` the entry as
/// the removal found it, the entry itself and never what a link points
/// to. What stays is told by its kind ([`Stays`]).
///
/// An entry goes only if it is a regular file one of the accounts holds:
/// this path, as the file it was when the walk saw it (cr-uv4-1, cr-uv5-2)
/// — and, where its version cannot answer for what it holds, a later
/// name of a file with several, holding what the walk read of it
/// (cr-uv7-1). TREE_FIDELITY D11 (slice 5): a link goes, as itself, only
/// while it holds the target an account holds it with — what `met` read of
/// it ([`crate::deletion::Content::Digest`], [`link_target_digest`]); one
/// that holds another, or of which nothing was read, stays. So does what
/// is no regular file, and a file no account holds as it now stands. Each
/// is told in the words for what it is.
///
/// A directory is asked about once what was removed below it has left it
/// empty, and goes only if the walk read it: this path, as this directory
/// (local-move-loses-uncarried). One put at the source since — empty or
/// not — stays, and so does everything above it. And it goes only where
/// the destination is known to have its counterpart (cr-r46-1): TREE_FIDELITY
/// D11, one of the sessions carried it, and it landed. One the move did not
/// carry stays and is told so.
///
/// One rule for a daemon's removal (`rm` with tickets) and for this
/// machine's (`admin::rm::delete_local_path`), so that a move removes
/// the same things, and says the same things of what it leaves, whatever
/// its route.
pub fn why_it_stays(
    accounts: &[&Closed],
    relative_path: &Path,
    met: &crate::deletion::Met,
) -> Option<std::io::Error> {
    use crate::deletion::{Content, MetKind};
    // cr-r46-7: the source itself is what the walk read at its path, or it
    // was put in that one's place: a file where a directory was read, or
    // a directory where a file was; a link, or what is no file, where
    // either was; another directory where one was. It stays, said so.
    if relative_path.as_os_str().is_empty() {
        let read_as = |kind| {
            accounts
                .iter()
                .any(|account| account.root_read == Some(kind))
        };
        // TREE_FIDELITY D3 (`tf-5e`): and a link read as the source itself
        // is the source only while a link stands there; a file or a
        // directory put in its place is not it.
        let replaced = match met.kind {
            MetKind::Directory => {
                read_as(RootRead::File)
                    || read_as(RootRead::Link)
                    || (read_as(RootRead::Directory)
                        && !accounts
                            .iter()
                            .any(|account| account.read_directory(b"", &met.version)))
            }
            MetKind::File => read_as(RootRead::Directory) || read_as(RootRead::Link),
            MetKind::Link => read_as(RootRead::Directory) || read_as(RootRead::File),
            MetKind::Other => {
                read_as(RootRead::Directory) || read_as(RootRead::File) || read_as(RootRead::Link)
            }
        };
        if replaced {
            return Some(Stays::Replaced.into());
        }
    }
    let why = match met.kind {
        MetKind::Directory => {
            let path = sent_path(relative_path);
            if accounts
                .iter()
                .any(|account| account.holds_directory(&path, &met.version))
            {
                return None;
            }
            if accounts
                .iter()
                .any(|account| account.read_directory(&path, &met.version))
            {
                Stays::NotCarried
            } else {
                Stays::NotRead
            }
        }
        // TREE_FIDELITY D11 (slice 5): a link goes as itself, only while it
        // holds the target its account holds — read, as it now stands, in
        // the directory that holds it.
        MetKind::Link
            if match &met.content {
                Content::Digest(target) => {
                    let path = sent_path(relative_path);
                    accounts
                        .iter()
                        .any(|account| account.holds_link(&path, target))
                }
                Content::NotAsked | Content::Unreadable => false,
            } =>
        {
            return None;
        }
        MetKind::Link => Stays::Link,
        MetKind::Other => Stays::NotAFile,
        MetKind::File
            if accounts.iter().any(|account| {
                let path = sent_path(relative_path);
                account.holds(&path, &met.version)
                    && match &met.content {
                        Content::NotAsked => true,
                        Content::Digest(digest) => account.holds_content(&path, digest),
                        Content::Unreadable => false,
                    }
            }) =>
        {
            return None;
        }
        MetKind::File => Stays::NotSent,
    };
    Some(why.into())
}

/// cr-uv2-1: why a move refuses its source, before anything is copied,
/// when it was typed as a directory (`link/`) and is a symbolic link. To
/// the transfer it is what the link points to; to the removal it is a link
/// that is never gone through — everything would be copied and nothing
/// removed. `mv` refuses the same operand. TREE_FIDELITY D3 (`tf-5e`): one
/// refusal, in these words, on every route, whatever the link points to — a
/// directory, a file, nothing — before anything is copied; typed without the
/// `/`, the link itself is what a move carries and removes.
pub fn a_link_typed_as_a_directory(typed: &str) -> String {
    // The operand without what was typed after its last name: `/`, `/.`.
    let mut link = typed;
    loop {
        let trimmed = link.trim_end_matches('/');
        let trimmed = trimmed.strip_suffix("/.").unwrap_or(trimmed);
        if trimmed == link {
            break;
        }
        link = trimmed;
    }
    let link = if link.is_empty() { typed } else { link };
    format!(
        "source '{typed}' is a symbolic link typed with a '/' after it: a move removes its \
         source, and nothing is removed through a link. Name the link as '{link}' to move the \
         link itself, or name what it points to"
    )
}

/// cr-r46-6: why a move refuses its source, before anything is copied,
/// when the source is itself a symbolic link, typed without a `/` after
/// it, on a system whose source carries no links (Windows: TREE_FIDELITY
/// D12, `tf-5e` — a Unix source carries the link itself): the removal never
/// goes through one, so what it pointed to was copied and the link then
/// refused.
pub fn a_link_as_the_source(typed: &str) -> String {
    format!(
        "source '{typed}' is a symbolic link, which a move does not carry: a move removes its \
         source, and nothing is removed through a link. Name what it points to"
    )
}

/// move-refusal-late: why a move refuses a source on this machine, before
/// anything is copied, when it stands in a directory this user may not
/// write: the removal takes the source by its name from that directory,
/// and never could. It was copied, the source's contents removed, and the
/// source itself then refused.
pub fn a_source_in_a_directory_this_user_may_not_write(typed: &str, parent: &str) -> String {
    format!(
        "source '{typed}' cannot be removed once it is copied: it is in '{parent}', which you \
         may not write, and a move removes its source by its name there. Nothing was copied. \
         Copy it instead, or make '{parent}' writable first"
    )
}

/// cr-r50-3: why a daemon refuses a move from one of its modules that is
/// read-only, when the move's session opens and before anything is
/// copied: a move removes its source once it is copied, and nothing may be
/// removed from such a module. It was copied — over what stood at the
/// destination — and the removal then refused, exit 1.
pub fn a_move_from_a_read_only_module(module: &str) -> String {
    format!(
        "module '{module}' is read-only, and a move removes its source once it is copied: \
         nothing was copied. Copy it instead, or move it from a module that is not read-only"
    )
}

/// cr-r46-6: why a move refuses a source on this machine whose last name
/// is `..`, or that is a root (`/`, a drive): a removal takes an entry by
/// its own name, and these have none. It was copied, and then refused.
pub fn no_name_a_move_removes(typed: &str) -> String {
    format!(
        "source '{typed}' cannot be removed once it is copied: it is '..' or a root, which a move \
         does not remove. Name the directory itself"
    )
}

/// cr-r46-6: the path is written as the current directory — `.`, `./`,
/// `./.`, and on Windows `.\` — and nothing else. A move of it moves what
/// is IN it and leaves the directory itself ([`crate::admin::rm::delete_local_path`]).
pub fn is_the_current_directory(path: &Path) -> bool {
    let mut parts = path.components().peekable();
    parts.peek().is_some() && parts.all(|part| part == std::path::Component::CurDir)
}

/// cr-uv2-1, cr-r46-6: what a move refuses of a source on this machine
/// before anything is copied — what its removal could not take, so that
/// everything would be copied and the source then refused:
///
/// - a source that is itself a symbolic link typed as a directory: `link/`
///   and `link/.`, and on Windows `link\` and `link\.` too
///   ([`crate::path_posix::typed_as_directory`]) — [`a_link_typed_as_a_directory`],
///   whatever it points to (TREE_FIDELITY D3, `tf-5e`: a directory, a file,
///   nothing); typed as itself, `link` is the link a Unix source carries and
///   the removal takes as itself, and is refused only where a source carries
///   no links (Windows: [`a_link_as_the_source`]);
/// - a source whose last name is `..`, or that is a root
///   ([`no_name_a_move_removes`]);
/// - move-refusal-late: a source that stands in a directory this user may
///   not write ([`a_source_in_a_directory_this_user_may_not_write`]) — the
///   removal takes the source by its name from that directory, and could
///   never. Asked on Linux, of the system, for this user as the process
///   runs (`faccessat`, `AT_EACCESS`); only "permission denied" refuses.
///   A read-only mount, a directory whose sticky bit keeps another's
///   entries, and what is below the source are not asked: what cannot be
///   removed of them is said once the copy is made, as before.
///
/// The current directory (`.`, [`is_the_current_directory`]) is not
/// refused: its contents are moved, and it stays. Asked by the entry
/// itself — the name with nothing after it, so that the system does not
/// resolve the link for the look. A source that is not there is not
/// refused here: the transfer says so.
pub fn refuse_a_local_source_a_move_cannot_remove(source: &Path) -> eyre::Result<()> {
    let typed = source.to_string_lossy();
    if is_the_current_directory(source) {
        return Ok(());
    }
    if source.file_name().is_none() {
        eyre::bail!(no_name_a_move_removes(&typed));
    }
    let itself: PathBuf = source.components().collect();
    let entry = std::fs::symlink_metadata(&itself);
    if entry.as_ref().is_ok_and(|entry| entry.is_symlink()) {
        // TREE_FIDELITY D3 (`tf-5e`): typed as a directory, the move would
        // copy what the link points to and its cleanup act on a directory
        // reached through a link — refused, whatever it points to. Typed as
        // itself, it is the link a move carries, where a source carries
        // links (`crate::rooted::RootLink`).
        if crate::path_posix::typed_as_directory(source) {
            eyre::bail!(a_link_typed_as_a_directory(&typed));
        }
        if crate::rooted::RootLink::as_typed(source) != crate::rooted::RootLink::Itself {
            eyre::bail!(a_link_as_the_source(&typed));
        }
    }
    if entry.is_ok() {
        if let Some(parent) = a_parent_this_user_may_not_write(&itself) {
            eyre::bail!(a_source_in_a_directory_this_user_may_not_write(
                &typed,
                &parent.to_string_lossy()
            ));
        }
    }
    Ok(())
}

/// move-refusal-late: the directory `itself` (a source, its name last) is
/// named in, when the system says this user may not write it — remove
/// names from it, which takes write and search permission. `None` when it
/// may, and when the answer is anything but "permission denied".
#[cfg(target_os = "linux")]
fn a_parent_this_user_may_not_write(itself: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let parent = match itself.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let named = std::ffi::CString::new(parent.as_os_str().as_bytes()).ok()?;
    // SAFETY: a valid C string for the path, and no buffer is written.
    let answer = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            named.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    if answer == 0 {
        return None;
    }
    (std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied)
        .then_some(parent)
}

/// Elsewhere the question is not asked (move-refusal-late: Linux only, as
/// it is run and proved there).
#[cfg(not(target_os = "linux"))]
fn a_parent_this_user_may_not_write(_itself: &Path) -> Option<PathBuf> {
    None
}

/// An entry's path below the removed path as a transfer's manifest writes
/// it (cr-uv3-1): `/` between names, and the exact bytes of a name that
/// is not text — what an account holds a file by.
pub fn sent_path(relative_path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        relative_path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        crate::path_posix::relative_path_to_posix(relative_path).into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i128 = 1_000_000_000;

    /// cr-uv7-1: an account holds a file's content by its path, and a
    /// path that did not land is struck from it with its version.
    #[test]
    fn an_account_holds_what_a_file_held_by_its_path() {
        let content = [7u8; 32];
        let other = [8u8; 32];
        let mut account = Account::of(Path::new("/srv/contents"));
        account.record(
            b"a",
            &Version {
                size: 1,
                mtime_nanos: 1,
                ctime_nanos: 1,
                device: 1,
                inode: 1,
            },
        );
        for name in [&b"a"[..], b"b", b"gone"] {
            account.record_content(name, &content);
        }
        let ticket = keep(account);
        confirm(&ticket, &[b"gone".to_vec()]);
        let accounts = held(&[ticket]).expect("kept");
        assert!(accounts[0].holds_content(b"a", &content));
        assert!(accounts[0].holds_content(b"b", &content));
        assert!(!accounts[0].holds_content(b"a", &other), "other content");
        assert!(!accounts[0].holds_content(b"c", &content), "another path");
        assert!(!accounts[0].holds_content(b"gone", &content), "struck");
    }

    /// cr-uv5-2: an account written from what a walk saw holds each file
    /// on the manifest as the walk saw it — changed in any way since, it
    /// is another file — and holds neither a file the walk saw that the
    /// manifest does not list, nor a name the walk never saw.
    #[test]
    fn an_account_is_written_from_what_the_walk_saw() {
        let seen = Version {
            size: 4,
            mtime_nanos: 1_700_000_000 * SECOND + 5,
            ctime_nanos: 1_700_000_000 * SECOND + 7,
            device: 1,
            inode: 9,
        };
        let sightings = Sightings::default();
        let root = Path::new("/srv/walked");
        assert!(
            sightings.account(root, &[name_key(b"a")]).is_empty(),
            "nothing seen, nothing held"
        );
        sightings.publish(vec![sighting(b"a", &seen), sighting(b"left-out", &seen)]);
        let account = sightings.account(root, &[name_key(b"a"), name_key(b"never-seen")]);
        assert_eq!(account.len(), 1, "what is listed AND was seen");
        let ticket = keep(account);
        confirm(&ticket, &[]);
        let accounts = held(&[ticket]).expect("kept");
        assert!(accounts[0].is_of(root));
        assert!(accounts[0].holds(b"a", &seen));
        // Rewritten since with as many bytes, its time put back: only the
        // time it was last changed says so.
        let rewritten = Version {
            ctime_nanos: seen.ctime_nanos + 1,
            ..seen
        };
        assert!(!accounts[0].holds(b"a", &rewritten));
        assert!(!accounts[0].holds(b"left-out", &seen));
        assert!(!accounts[0].holds(b"never-seen", &seen));
    }

    fn version(size: u64, mtime_nanos: i128) -> Version {
        Version {
            size,
            mtime_nanos,
            ctime_nanos: mtime_nanos + 5,
            device: 7,
            inode: 42,
        }
    }

    /// An account holds a file by its path and everything it was, and
    /// nothing it was not told of; a ticket asks for its own account, and
    /// tickets are answered all together or not at all.
    #[test]
    fn an_account_holds_what_was_sent_and_a_ticket_asks_for_it() {
        let at = 1_700_000_000 * SECOND + 120_000_000;
        let mut account = Account::of(Path::new("/srv/m/src"));
        account.record(b"a.txt", &version(5, at));
        account.record(b"sub/b\xff.bin", &version(0, -3));
        account.record(b"", &version(9, 1));
        account.record(b"a.txt", &version(5, at));
        let ticket = keep(account);
        assert_eq!(ticket.len(), TICKET_BYTES);
        confirm(&ticket, &[]);

        let accounts = held(std::slice::from_ref(&ticket)).expect("kept");
        let account = &accounts[0];
        assert_eq!(account.len(), 3, "a file told of twice is one");
        assert!(account.holds(b"a.txt", &version(5, at)));
        assert!(account.holds(b"sub/b\xff.bin", &version(0, -3)));
        assert!(account.holds(b"", &version(9, 1)));
        for (path, other) in [
            (&b"a.txt"[..], version(6, at)),
            (b"A.txt", version(5, at)),
            (b"a.tx", version(5, at)),
            (b"sub/b\xef\xbf\xbd.bin", version(0, -3)),
            (b"new.txt", version(5, at)),
        ] {
            assert!(!account.holds(path, &other), "{path:?} {other:?}");
        }

        // Another session's ticket is another account.
        let mut other = Account::of(Path::new("/srv/m/src"));
        other.record(b"new.txt", &version(5, at));
        let second = keep(other);
        confirm(&second, &[]);
        assert_ne!(ticket, second);
        let both = held(&[ticket.clone(), second.clone()]).expect("both kept");
        assert!(!both[0].holds(b"new.txt", &version(5, at)));
        assert!(both[1].holds(b"new.txt", &version(5, at)));

        // One ticket nothing answers to, and none of them is answered.
        assert!(held(&[ticket.clone(), vec![0u8; TICKET_BYTES]]).is_none());
        assert!(held(&[ticket[..8].to_vec()]).is_none());
        assert!(held(&[Vec::new()]).is_none());
        // No ticket asks for nothing, and gets it.
        assert!(held(&[]).is_some_and(|none| none.is_empty()));
        // A ticket is not used up.
        assert!(held(&[ticket]).is_some());
    }

    /// cr-uv4-1: a file is held as the file it was. The reviewer's case —
    /// other contents of the same length, written 800 ms later in the
    /// same second — is another file; so is one whose time was put back
    /// (its change time moved), and one put in its place (another file
    /// altogether, of the same size and times).
    #[test]
    fn a_file_rewritten_within_the_second_is_not_the_file_that_was_sent() {
        let sent = Version {
            size: 4096,
            mtime_nanos: 1_800_000_000 * SECOND + 100_000_000,
            ctime_nanos: 1_800_000_000 * SECOND + 100_000_000,
            device: 7,
            inode: 42,
        };
        let mut account = Account::of(Path::new("/srv/m/src"));
        account.record(b"f.bin", &sent);
        let ticket = keep(account);
        confirm(&ticket, &[]);
        let account = &held(&[ticket]).expect("kept")[0];
        assert!(account.holds(b"f.bin", &sent));

        let later = sent.mtime_nanos + 800_000_000;
        assert_eq!(later / SECOND, sent.mtime_nanos / SECOND, "the same second");
        let rewritten = Version {
            mtime_nanos: later,
            ctime_nanos: later,
            ..sent
        };
        assert!(!account.holds(b"f.bin", &rewritten));
        // Each of the two times tells by itself.
        let written_later = Version {
            mtime_nanos: later,
            ..sent
        };
        assert!(!account.holds(b"f.bin", &written_later));
        // Written to, and its time put back: the change time tells.
        let put_back = Version {
            ctime_nanos: later,
            ..sent
        };
        assert!(!account.holds(b"f.bin", &put_back));
        // Another file under the name, with the size and both times.
        let replaced = Version { inode: 43, ..sent };
        assert!(!account.holds(b"f.bin", &replaced));
        let elsewhere = Version { device: 8, ..sent };
        assert!(!account.holds(b"f.bin", &elsewhere));
    }

    /// cr-uv4-1: an account answers nothing until its session has ended
    /// well — the ticket is given before a byte of any file has gone —
    /// and then holds nothing the receiving end said it does not have.
    /// One whose session never ends well is never answered.
    #[test]
    fn an_account_answers_only_once_its_session_has_ended_well() {
        let at = 1_700_000_000 * SECOND;
        let mut account = Account::of(Path::new("/srv/m/src"));
        for path in [
            &b"landed.txt"[..],
            b"failed.txt",
            b"sub/bad\xff.bin",
            b"kept",
        ] {
            account.record(path, &version(1, at));
        }
        let ticket = keep(account);
        assert!(
            held(std::slice::from_ref(&ticket)).is_none(),
            "the session has not ended"
        );
        // It may yet: worth a wait. A ticket nothing answers to is not.
        assert!(pending(std::slice::from_ref(&ticket)));
        assert!(!pending(&[ticket.clone(), vec![0u8; TICKET_BYTES]]));
        assert!(!pending(&[ticket[..4].to_vec()]));
        assert!(!pending(&[]));
        // A word about another ticket confirms nothing here.
        confirm(&[0u8; TICKET_BYTES], &[]);
        confirm(&ticket[..4], &[]);
        assert!(held(std::slice::from_ref(&ticket)).is_none());

        confirm(
            &ticket,
            &[
                b"failed.txt".to_vec(),
                b"sub/bad\xff.bin".to_vec(),
                b"never sent".to_vec(),
            ],
        );
        assert!(!pending(std::slice::from_ref(&ticket)), "it has ended");
        let accounts = held(std::slice::from_ref(&ticket)).expect("confirmed");
        let account = &accounts[0];
        assert_eq!(account.len(), 2);
        assert!(account.holds(b"landed.txt", &version(1, at)));
        assert!(account.holds(b"kept", &version(1, at)));
        assert!(!account.holds(b"failed.txt", &version(1, at)));
        assert!(!account.holds(b"sub/bad\xff.bin", &version(1, at)));
        // The text a name that is not text is shown as is another path.
        assert!(!account.holds(b"sub/bad\xef\xbf\xbd.bin", &version(1, at)));
        // Confirmed once: a second word changes nothing.
        confirm(&ticket, &[b"landed.txt".to_vec()]);
        assert!(
            held(std::slice::from_ref(&ticket)).unwrap()[0].holds(b"landed.txt", &version(1, at))
        );

        // A session that ended without a whole word on what landed.
        let mut lost = Account::of(Path::new("/srv/m/src"));
        lost.record(b"x", &version(1, at));
        let lost = keep(lost);
        forget(&lost);
        confirm(&lost, &[]);
        assert!(held(&[lost]).is_none());
    }

    /// TREE_FIDELITY D11 (slice 3): of the directories a walk read, an
    /// account holds those its session carried — on its manifest, and not
    /// among what the destination says did not land — and knows the rest
    /// as read and not carried: one beside the way the run did not select,
    /// one whose own entry failed. cr-r46-1 held, before directories were
    /// carried, those on the way to a file that landed: an empty one, and
    /// one whose every file failed, were not held.
    #[test]
    fn an_account_holds_a_directory_its_session_carried() {
        let dir = |inode: u64| Version {
            size: 0,
            mtime_nanos: 0,
            ctime_nanos: 0,
            device: 3,
            inode,
        };
        // The last a name that is not text, by its bytes; each with whether
        // the session carried it.
        let names: [(&[u8], bool); 8] = [
            (b"", true),
            (b"empty", true),
            (b"deep", true),
            (b"deep/a", true),
            (b"deep/a/b", true),
            (b"deep/a/side", false),
            (b"failed", true),
            (b"raw\xff", true),
        ];
        let mut account = Account::of(Path::new("/srv/m/old"));
        for (inode, (name, carried)) in names.iter().enumerate() {
            account.record_directory(name, &dir(inode as u64), *carried);
        }
        for name in [
            &b"f.txt"[..],
            b"deep/a/b/c.txt",
            b"failed/only.txt",
            b"raw\xff/x",
        ] {
            account.record(name, &version(1, 1));
        }
        let ticket = keep(account);
        // The directory `failed` did not land, nor the file in it.
        confirm(&ticket, &[b"failed/only.txt".to_vec(), b"failed".to_vec()]);
        let account = &held(&[ticket]).expect("kept")[0];
        for (inode, (name, _)) in names.iter().enumerate() {
            let carried = !matches!(*name, b"deep/a/side" | b"failed");
            assert_eq!(
                account.holds_directory(name, &dir(inode as u64)),
                carried,
                "{:?}",
                String::from_utf8_lossy(name)
            );
            assert!(account.read_directory(name, &dir(inode as u64)));
            // Another directory at the name is neither.
            assert!(!account.read_directory(name, &dir(100 + inode as u64)));
        }

        // Every file failed, the directories carried: they are held — the
        // destination has them — and a move's removal takes none while a
        // file failed (D-2026-07-30-1), nor one that holds what stays.
        let mut failed = Account::of(Path::new("/srv/m/old"));
        failed.record_directory(b"", &dir(0), true);
        failed.record_directory(b"sub", &dir(1), true);
        failed.record(b"sub/f", &version(1, 1));
        let ticket = keep(failed);
        confirm(&ticket, &[b"sub/f".to_vec()]);
        let failed = &held(&[ticket]).expect("kept")[0];
        assert!(failed.holds_directory(b"", &dir(0)));
        assert!(failed.holds_directory(b"sub", &dir(1)));
        assert!(failed.read_directory(b"sub", &dir(1)));
    }

    /// cr-r46-7: the source itself goes only as what the walk read at its
    /// path. A file where a directory was read, a directory where a file
    /// was, a link or what is no file where either was, another directory
    /// where one was: each is the source replaced, a kind of its own. What
    /// was read there is asked about as any entry is.
    #[test]
    fn the_source_itself_is_what_the_walk_read_there() {
        use crate::deletion::{Content, Met, MetKind};
        let met = |kind, version| Met {
            kind,
            version,
            links: 1,
            content: Content::NotAsked,
        };
        let dir = |inode: u64| Version {
            size: 0,
            mtime_nanos: 0,
            ctime_nanos: 0,
            device: 3,
            inode,
        };
        let closed = |account: Account| {
            let ticket = keep(account);
            confirm(&ticket, &[]);
            held(&[ticket]).expect("kept").pop().expect("one")
        };
        let why = |account: &Closed, met: Met| {
            why_it_stays(&[account], Path::new(""), &met)
                .map(|error| Stays::of(&error).expect("a kind of its own"))
        };

        let mut tree = Account::of(Path::new("/srv/m/src"));
        tree.record_directory(b"", &dir(1), true);
        tree.record_directory(b"sub", &dir(2), true);
        tree.record(b"sub/f", &version(1, 1));
        let tree = closed(tree);
        assert_eq!(why(&tree, met(MetKind::Directory, dir(1))), None);
        for (kind, version) in [
            (MetKind::Directory, dir(9)),
            (MetKind::File, version(1, 1)),
            (MetKind::Link, version(0, 1)),
            (MetKind::Other, version(0, 1)),
        ] {
            assert_eq!(
                why(&tree, met(kind, version)),
                Some(Stays::Replaced),
                "{kind:?}"
            );
        }

        let mut one = Account::of(Path::new("/srv/m/one.txt"));
        one.record(b"", &version(4, 4));
        let one = closed(one);
        assert_eq!(why(&one, met(MetKind::File, version(4, 4))), None);
        // The file written to since: not the file that was sent.
        assert_eq!(
            why(&one, met(MetKind::File, version(5, 4))),
            Some(Stays::NotSent)
        );
        for (kind, version) in [
            (MetKind::Directory, dir(1)),
            (MetKind::Link, version(0, 1)),
            (MetKind::Other, version(0, 1)),
        ] {
            assert_eq!(
                why(&one, met(kind, version)),
                Some(Stays::Replaced),
                "{kind:?}"
            );
        }
        assert_eq!(Stays::Replaced.words(), REPLACED_SOURCE_STAYS);
    }

    /// cr-r46-1: a move's removal tells each reason it leaves an entry by
    /// a kind of its own, the words beside it: a directory the walk read
    /// that the move did not carry (TREE_FIDELITY D11) is not one it did
    /// not read.
    #[test]
    fn a_directory_left_is_told_by_why() {
        use crate::deletion::{Content, Met, MetKind};
        let dir = |inode: u64| Version {
            size: 0,
            mtime_nanos: 0,
            ctime_nanos: 0,
            device: 3,
            inode,
        };
        let mut account = Account::of(Path::new("/srv/m/old"));
        account.record_directory(b"", &dir(1), true);
        account.record_directory(b"full", &dir(2), true);
        account.record_directory(b"empty", &dir(3), false);
        account.record(b"full/f", &version(1, 1));
        let ticket = keep(account);
        confirm(&ticket, &[]);
        let accounts = held(&[ticket]).expect("kept");
        let accounts: Vec<&Closed> = accounts.iter().map(Arc::as_ref).collect();
        let met = |kind, version| Met {
            kind,
            version,
            links: 1,
            content: Content::NotAsked,
        };
        let why = |name: &str, met: Met| {
            why_it_stays(&accounts, Path::new(name), &met).map(|error| {
                assert_eq!(error.to_string(), Stays::of(&error).unwrap().words());
                Stays::of(&error).expect("a kind of its own")
            })
        };
        assert_eq!(why("full", met(MetKind::Directory, dir(2))), None);
        assert_eq!(why("", met(MetKind::Directory, dir(1))), None);
        assert_eq!(
            why("empty", met(MetKind::Directory, dir(3))),
            Some(Stays::NotCarried)
        );
        assert_eq!(
            why("empty", met(MetKind::Directory, dir(9))),
            Some(Stays::NotRead)
        );
        assert_eq!(why("full/f", met(MetKind::File, version(1, 1))), None);
        assert_eq!(
            why("full/f", met(MetKind::File, version(2, 1))),
            Some(Stays::NotSent)
        );
        assert_eq!(
            why("full/l", met(MetKind::Link, version(0, 1))),
            Some(Stays::Link)
        );
        assert_eq!(
            why("full/p", met(MetKind::Other, version(0, 1))),
            Some(Stays::NotAFile)
        );
    }

    /// TREE_FIDELITY D11 (slice 5): a link the move sent goes, as itself,
    /// only while it holds the target its account holds it with — as the
    /// removal reads it: one holding another since, one put at another name,
    /// and one of which nothing could be read stay, said as links.
    #[cfg(unix)]
    #[test]
    fn a_link_goes_only_while_it_holds_the_target_that_was_sent() {
        use crate::deletion::{Content, Met, MetKind};
        let sightings = Sightings::default();
        sightings.publish(vec![
            link_sighting(b"l", b"to/a"),
            link_sighting(b"sub/\xff", b"t\xfe"),
        ]);
        let listed = [name_key(b"l"), name_key(b"sub/\xff")];
        let account = sightings.account(Path::new("/srv/m/old"), &listed);
        let ticket = keep(account);
        confirm(&ticket, &[]);
        let accounts = held(&[ticket]).expect("kept");
        let accounts: Vec<&Closed> = accounts.iter().map(Arc::as_ref).collect();
        let link = |target: Option<&[u8]>| Met {
            kind: MetKind::Link,
            version: version(0, 1),
            links: 1,
            content: target.map_or(Content::Unreadable, |target| {
                Content::Digest(link_target_digest(target))
            }),
        };
        let why = |name: &[u8], met: Met| {
            use std::os::unix::ffi::OsStrExt as _;
            why_it_stays(
                &accounts,
                Path::new(std::ffi::OsStr::from_bytes(name)),
                &met,
            )
            .map(|error| Stays::of(&error).expect("a kind of its own"))
        };
        assert_eq!(why(b"l", link(Some(b"to/a"))), None);
        assert_eq!(why(b"sub/\xff", link(Some(b"t\xfe"))), None);
        assert_eq!(why(b"l", link(Some(b"to/b"))), Some(Stays::Link));
        assert_eq!(why(b"m", link(Some(b"to/a"))), Some(Stays::Link));
        assert_eq!(why(b"l", link(None)), Some(Stays::Link));
        // A file of the link's name and version is no link the move sent.
        assert_eq!(
            why(
                b"l",
                Met {
                    kind: MetKind::File,
                    ..link(Some(b"to/a"))
                }
            ),
            Some(Stays::NotSent)
        );
    }

    /// TREE_FIDELITY D3, D11 (`tf-5e`): a source that is one link, typed as
    /// itself, is read as one: the removal takes it — itself — while it
    /// holds the target that was sent; one holding another target since
    /// stays as a link; a file or a directory put at its path since is not
    /// the source that was read, and stays as that; and one whose delivery
    /// failed (struck when the account is confirmed) stays.
    #[cfg(unix)]
    #[test]
    fn a_source_that_is_one_link_goes_only_as_the_link_that_was_sent() {
        use crate::deletion::{Content, Met, MetKind};
        let accounts_of = |not_landed: &[Vec<u8>]| {
            let sightings = Sightings::default();
            sightings.publish(vec![link_sighting(b"", b"to/a")]);
            let account = sightings.account(Path::new("/srv/m/link"), &[name_key(b"")]);
            let ticket = keep(account);
            confirm(&ticket, not_landed);
            held(&[ticket]).expect("kept")
        };
        let met = |kind: MetKind, target: Option<&[u8]>| Met {
            kind,
            version: version(0, 1),
            links: 1,
            content: target.map_or(Content::NotAsked, |target| {
                Content::Digest(link_target_digest(target))
            }),
        };
        let landed = accounts_of(&[]);
        let accounts: Vec<&Closed> = landed.iter().map(Arc::as_ref).collect();
        let why = |met: Met| {
            why_it_stays(&accounts, Path::new(""), &met)
                .map(|error| Stays::of(&error).expect("a kind of its own"))
        };
        assert_eq!(why(met(MetKind::Link, Some(b"to/a"))), None);
        assert_eq!(why(met(MetKind::Link, Some(b"to/b"))), Some(Stays::Link));
        assert_eq!(why(met(MetKind::File, None)), Some(Stays::Replaced));
        assert_eq!(why(met(MetKind::Directory, None)), Some(Stays::Replaced));
        let failed = accounts_of(&[Vec::new()]);
        let accounts: Vec<&Closed> = failed.iter().map(Arc::as_ref).collect();
        assert_eq!(
            why_it_stays(&accounts, Path::new(""), &met(MetKind::Link, Some(b"to/a")))
                .map(|error| Stays::of(&error).expect("a kind of its own")),
            Some(Stays::Link),
            "a link whose delivery failed stays"
        );
    }

    /// cr-uv4-1: an account is of one place — the path its session read —
    /// however that path is spelled, and of no other.
    #[test]
    fn an_account_is_of_the_place_its_session_read() {
        let mut account = Account::of(Path::new("/srv/m/src/"));
        account.record(b"a", &version(1, 1));
        let ticket = keep(account);
        confirm(&ticket, &[]);
        let account = &held(&[ticket]).unwrap()[0];
        for same in ["/srv/m/src", "/srv/m/src/", "/srv/m/./src/."] {
            assert!(account.is_of(Path::new(same)), "{same}");
        }
        for other in ["/srv/m/src2", "/srv/m", "/srv/m/src/sub", "/srv/other/src"] {
            assert!(!account.is_of(Path::new(other)), "{other}");
        }
    }

    /// What a file's metadata gives: its size and its time to the part of
    /// a second the filesystem keeps; a write is another version.
    #[test]
    fn a_version_is_read_from_the_file_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("f");
        std::fs::write(&file, b"1234").unwrap();
        let at = crate::wire_metadata::system_time_of(1_800_000_000)
            + std::time::Duration::from_nanos(100_000_000);
        std::fs::set_times(&file, std::fs::FileTimes::new().set_modified(at)).unwrap();
        let first = Version::of(&std::fs::metadata(&file).unwrap());
        assert_eq!(first.size, 4);
        assert_eq!(first.mtime_nanos / SECOND, 1_800_000_000);
        // Other contents of the same length, 800 ms later in that second.
        std::fs::write(&file, b"abcd").unwrap();
        let later = crate::wire_metadata::system_time_of(1_800_000_000)
            + std::time::Duration::from_nanos(900_000_000);
        std::fs::set_times(&file, std::fs::FileTimes::new().set_modified(later)).unwrap();
        let second = Version::of(&std::fs::metadata(&file).unwrap());
        assert_eq!(second.size, first.size);
        assert_eq!(second.mtime_nanos / SECOND, first.mtime_nanos / SECOND);
        if first.mtime_nanos % SECOND != 0 {
            // (A filesystem that keeps whole seconds cannot show this.)
            assert_ne!(second, first);
            assert_eq!(second.mtime_nanos - first.mtime_nanos, 800_000_000);
        }
        #[cfg(unix)]
        {
            // And its time put back, the change time has still moved.
            std::thread::sleep(Duration::from_millis(20));
            std::fs::set_times(&file, std::fs::FileTimes::new().set_modified(at)).unwrap();
            let put_back = Version::of(&std::fs::metadata(&file).unwrap());
            assert_eq!(put_back.mtime_nanos, first.mtime_nanos);
            assert_eq!(put_back.inode, first.inode);
            assert_ne!(put_back.ctime_nanos, first.ctime_nanos);
        }
    }

    /// cr-uv4-5: what is kept of moves stays within its bounds. An
    /// account that by itself holds more files than may be kept gets no
    /// ticket and pushes nothing out — it used to push every older
    /// account out and be kept whole. Otherwise the oldest accounts make
    /// room, for the files and for the number of accounts alike, and a
    /// session still open counts like any other.
    #[test]
    fn what_is_kept_of_moves_stays_within_its_bounds() {
        let bounds = Bounds {
            files: 10,
            accounts: 3,
        };
        let of = |files: usize| {
            let mut account = Account::of(Path::new("/srv/m/src"));
            for at in 0..files {
                account.record(format!("f{at}").as_bytes(), &version(1, at as i128));
            }
            account
        };
        let mut kept: HashMap<[u8; TICKET_BYTES], Kept> = HashMap::new();
        let first = keep_within(&mut kept, of(4), bounds).expect("kept");
        let second = keep_within(&mut kept, of(4), bounds).expect("kept");
        // One account over the bound by itself: no ticket, and both
        // older accounts are still there.
        assert!(keep_within(&mut kept, of(11), bounds).is_none());
        assert_eq!(kept.len(), 2);
        assert!(kept.contains_key(&first) && kept.contains_key(&second));
        // One that fits only without the oldest: the oldest goes.
        let third = keep_within(&mut kept, of(5), bounds).expect("kept");
        assert!(!kept.contains_key(&first), "the oldest made room");
        assert!(kept.contains_key(&second) && kept.contains_key(&third));
        let held: usize = kept.values().map(|held| held.state.len()).sum();
        assert_eq!(held, 9);
        // One the size of the bound itself is kept, alone.
        let whole = keep_within(&mut kept, of(10), bounds).expect("kept");
        assert_eq!(kept.len(), 1);
        assert!(kept.contains_key(&whole));

        // The number of accounts is bounded too, whatever they hold: a
        // session that sent nothing has a ticket all the same.
        let mut kept: HashMap<[u8; TICKET_BYTES], Kept> = HashMap::new();
        let tickets: Vec<_> = (0..5)
            .map(|_| keep_within(&mut kept, of(0), bounds).expect("kept"))
            .collect();
        assert_eq!(kept.len(), 3);
        for (at, ticket) in tickets.iter().enumerate() {
            assert_eq!(kept.contains_key(ticket), at >= 2, "the {at}th");
        }
    }
}

/// cr-uv8-1: what a file holds is known only of the file as it was seen.
#[cfg(all(test, unix))]
mod content_tests {
    use super::*;
    use std::os::unix::fs::{FileExt as _, MetadataExt as _};

    /// A hook on each read of what the file at `path` holds, while the
    /// guard lives.
    struct Hooked((u64, u64));

    impl Drop for Hooked {
        fn drop(&mut self) {
            if let Ok(mut hooks) = WHILE_CONTENT_IS_READ_HOOKS.lock() {
                hooks.retain(|(file, _)| *file != self.0);
            }
        }
    }

    fn hook(path: &Path, hook: impl Fn(&'static str, u64) + Send + Sync + 'static) -> Hooked {
        let metadata = std::fs::metadata(path).unwrap();
        let file = (metadata.dev(), metadata.ino());
        WHILE_CONTENT_IS_READ_HOOKS
            .lock()
            .unwrap()
            .push((file, Arc::new(hook)));
        Hooked(file)
    }

    fn seen(path: &Path) -> Version {
        Version::of(&std::fs::symlink_metadata(path).unwrap())
    }

    fn mtime_of(path: &Path) -> std::time::SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    /// Unchanged, its digest. Written to once read — its first bytes,
    /// which the digest has, as many as there were, its time put back, so
    /// that no look but at the time it was last changed sees it — or
    /// another file of the same bytes and time: nothing is known of what
    /// it holds.
    #[test]
    fn a_content_is_known_only_of_the_file_as_it_was_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("one");
        std::fs::write(&path, b"one file").unwrap();
        let version = seen(&path);
        assert_eq!(
            content_of(&std::fs::File::open(&path).unwrap(), &version).unwrap(),
            *blake3::hash(b"one file").as_bytes()
        );
        {
            let target = path.clone();
            let _hooked = hook(&path, move |stage, _| {
                if stage == "read" {
                    let was = mtime_of(&target);
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&target)
                        .unwrap();
                    file.write_at(b"two", 0).unwrap();
                    std::fs::set_times(&target, std::fs::FileTimes::new().set_modified(was))
                        .unwrap();
                }
            });
            assert!(content_of(&std::fs::File::open(&path).unwrap(), &version).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"two file", "it was written");

        let version = seen(&path);
        let other = tmp.path().join("other");
        std::fs::write(&other, b"two file").unwrap();
        std::fs::set_times(
            &other,
            std::fs::FileTimes::new().set_modified(mtime_of(&path)),
        )
        .unwrap();
        assert_eq!(seen(&other).mtime_nanos, version.mtime_nanos);
        assert!(content_of(&std::fs::File::open(&other).unwrap(), &version).is_err());
        assert!(content_of(&std::fs::File::open(&path).unwrap(), &version).is_ok());
    }

    /// cr-uv9-2: a descriptor that is not the file as it was seen — another
    /// file, of the same bytes and time, or this one changed — is not read
    /// at all: nothing of it is consumed.
    #[test]
    fn a_file_that_is_not_the_one_is_not_read() {
        use std::io::Seek as _;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("one");
        std::fs::write(&path, vec![1u8; 70_000]).unwrap();
        let version = seen(&path);
        let other = tmp.path().join("other");
        std::fs::write(&other, vec![1u8; 70_000]).unwrap();
        std::fs::set_times(
            &other,
            std::fs::FileTimes::new().set_modified(mtime_of(&path)),
        )
        .unwrap();
        let mut file = std::fs::File::open(&other).unwrap();
        assert!(content_of(&file, &version).is_err());
        assert_eq!(file.stream_position().unwrap(), 0, "another file");

        let was = mtime_of(&path);
        std::fs::write(&path, vec![2u8; 70_000]).unwrap();
        std::fs::set_times(&path, std::fs::FileTimes::new().set_modified(was)).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        assert!(content_of(&file, &version).is_err());
        assert_eq!(file.stream_position().unwrap(), 0, "the file changed");
    }

    /// No further than the size it was seen with: a file that grows as it
    /// is read is not read on, and is not the file that was seen.
    #[test]
    fn a_content_read_goes_no_further_than_the_size_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("growing");
        std::fs::write(&path, b"one file").unwrap();
        let version = seen(&path);
        let read = Arc::new(Mutex::new(None));
        {
            let (target, read) = (path.clone(), Arc::clone(&read));
            let _hooked = hook(&path, move |stage, so_far| match stage {
                "reading" => {
                    use std::io::Write as _;
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(&target)
                        .unwrap()
                        .write_all(&[7u8; 100_000])
                        .unwrap();
                }
                "read" => *read.lock().unwrap() = Some(so_far),
                _ => {}
            });
            assert!(content_of(&std::fs::File::open(&path).unwrap(), &version).is_err());
        }
        assert_eq!(*read.lock().unwrap(), Some(version.size));
    }
}
