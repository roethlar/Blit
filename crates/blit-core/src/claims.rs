//! TRANSFER_RULINGS T2 (D-2026-11-27-4 (2)): one run never accounts one
//! destination file to two source names.
//!
//! Only the destination knows that two names are one file there — by case,
//! by the form of an accented letter, by a hard link — so it decides, and by
//! what the file IS: its identity, the device and file number the system
//! gives it, never its name. Each destination file a run vouches for is
//! CLAIMED under the exact source name it is vouched for — accepted as up to
//! date, passed over by `--ignore-existing`, or opened to be written (before
//! it is cut short, before any attribute of it changes, before any cleanup).
//! A claim is made in one step, so of two writers at once exactly one holds
//! it; a second name that meets a claimed file is not written and is not
//! counted as delivered — it fails as [`SameFile`], which carries both names
//! exactly (D-2026-11-24-1: a structured fact, never read from words).
//!
//! The identity comes with the look a run already makes of a file — the
//! comparison's directory sweep or its stat, the writer's `fstat` of what it
//! opened — so a run that changes nothing makes no system call for it.
//!
//! On Windows no look the comparison makes carries a file's identity, and
//! nothing here has been run there: [`identity_of`] gives none, nothing is
//! claimed, and a transfer there behaves as it did before T2 (blocked on a
//! Windows host to be built and run).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The exact name an entry is vouched for under: its text, and its bytes
/// where its name is not text (contract v7, D-F).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryName {
    pub text: String,
    pub raw: Option<Vec<u8>>,
}

impl EntryName {
    pub fn of(text: &str, raw: Option<&[u8]>) -> Self {
        Self {
            text: text.to_string(),
            raw: raw.map(<[u8]>::to_vec),
        }
    }

    /// How the name is shown to a person — never an identity.
    pub fn shown(&self) -> &str {
        crate::transfers::failures::shown_path(&self.text)
    }
}

/// Which file a destination file is: its device and its number there.
pub type FileIdentity = (u64, u64);

/// The identity a look at a file gives, where the system gives one in the
/// look itself (Unix, macOS among them); none elsewhere.
pub fn identity_of(meta: &std::fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some((meta.dev(), meta.ino()))
    }
    // BLOCKED (Windows host): a Windows look gives no file ID here — the
    // directory sweep's records carry none, and reading one is a handle and
    // a call per file. Until that is built and run on Windows, no file is
    // claimed there and a transfer behaves as before T2.
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// The clash: `name` met a destination file this run had already vouched
/// for under `other` — it is not written and not counted as delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameFile {
    pub name: EntryName,
    pub other: EntryName,
}

impl std::fmt::Display for SameFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "not copied: {} is the same file as {} at the destination",
            self.name.shown(),
            self.other.shown()
        )
    }
}

impl std::error::Error for SameFile {}

/// The clash `error` carries — anywhere in its chain, or inside an I/O error
/// it was made from — found by its type, never by its words.
pub fn same_file_of(error: &eyre::Report) -> Option<&SameFile> {
    error.downcast_ref::<SameFile>().or_else(|| {
        error.chain().find_map(|cause| {
            cause.downcast_ref::<SameFile>().or_else(|| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::get_ref)
                    .and_then(|inner| inner.downcast_ref::<SameFile>())
            })
        })
    })
}

/// The clash an I/O error carries, as [`same_file_of`] finds it.
pub fn same_file_in_io(error: &std::io::Error) -> Option<&SameFile> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SameFile>())
}

/// Lock shards: a claim is one short critical section, taken by every
/// checker and writer thread at once on a tree of small files.
const SHARDS: usize = 16;

/// The claims of one run on its destination's files, by identity.
#[derive(Debug, Default)]
pub struct DestinationClaims {
    shards: [Mutex<HashMap<FileIdentity, Arc<EntryName>>>; SHARDS],
    /// When a session of the run last used them — for a keeper of several
    /// runs' claims to let go of a run long finished.
    touched: Mutex<Option<std::time::Instant>>,
}

impl DestinationClaims {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note that a session of the run is using them now.
    pub fn touch(&self) {
        *self
            .touched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    }

    /// How long since a session last used them (never: since forever).
    pub fn idle_for(&self) -> std::time::Duration {
        self.touched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map_or(std::time::Duration::MAX, |at| at.elapsed())
    }

    fn shard(&self, identity: FileIdentity) -> &Mutex<HashMap<FileIdentity, Arc<EntryName>>> {
        let (dev, ino) = identity;
        &self.shards[((ino ^ dev.rotate_left(17)) as usize) % SHARDS]
    }

    /// Claim `identity` for `name`, in one step: held already by `name`, or
    /// by no one, it is `name`'s; held by another name, that is the clash.
    /// No identity — a system that gives none — claims nothing.
    pub fn claim(&self, identity: Option<FileIdentity>, name: &EntryName) -> Result<(), SameFile> {
        let Some(identity) = identity else {
            return Ok(());
        };
        let mut shard = self
            .shard(identity)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match shard.get(&identity) {
            Some(holder) if holder.as_ref() == name => Ok(()),
            Some(holder) => Err(SameFile {
                name: name.clone(),
                other: holder.as_ref().clone(),
            }),
            None => {
                shard.insert(identity, Arc::new(name.clone()));
                Ok(())
            }
        }
    }

    /// Whether `identity` is held by a name other than `name` — the clash a
    /// write would meet — without claiming it.
    pub fn check(&self, identity: Option<FileIdentity>, name: &EntryName) -> Result<(), SameFile> {
        let Some(identity) = identity else {
            return Ok(());
        };
        let shard = self
            .shard(identity)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match shard.get(&identity) {
            Some(holder) if holder.as_ref() != name => Err(SameFile {
                name: name.clone(),
                other: holder.as_ref().clone(),
            }),
            _ => Ok(()),
        }
    }

    /// The name `identity` is claimed under, if any.
    pub fn holder(&self, identity: FileIdentity) -> Option<EntryName> {
        self.shard(identity)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&identity)
            .map(|holder| holder.as_ref().clone())
    }

    /// A claim lasts as long as the file it names: where a write by `name`
    /// took away the last name of the file `identity`, the claim on it ends
    /// — the system may give its number to another file at once.
    pub fn release(&self, identity: FileIdentity, name: &EntryName) {
        let mut shard = self
            .shard(identity)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shard
            .get(&identity)
            .is_some_and(|holder| holder.as_ref() == name)
        {
            shard.remove(&identity);
        }
    }

    /// How many files are claimed.
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What one writer claims with: the run's claims and the exact name of the
/// entry it writes. With no claims (a caller that keeps none) it claims
/// nothing.
#[derive(Debug, Clone)]
pub struct Claimer {
    claims: Option<Arc<DestinationClaims>>,
    name: EntryName,
}

impl Claimer {
    pub fn new(claims: Option<&Arc<DestinationClaims>>, text: &str, raw: Option<&[u8]>) -> Self {
        Self {
            claims: claims.cloned(),
            name: EntryName::of(text, raw),
        }
    }

    /// A claimer that claims nothing.
    pub fn none() -> Self {
        Self {
            claims: None,
            name: EntryName::of("", None),
        }
    }

    pub fn name(&self) -> &EntryName {
        &self.name
    }

    /// Claim the file `identity`, as an I/O error carrying the clash.
    pub fn claim(&self, identity: Option<FileIdentity>) -> std::io::Result<()> {
        match &self.claims {
            Some(claims) => claims
                .claim(identity, &self.name)
                .map_err(std::io::Error::other),
            None => Ok(()),
        }
    }

    /// Claim the file a look at it describes.
    pub fn claim_looked(&self, meta: &std::fs::Metadata) -> std::io::Result<()> {
        self.claim(identity_of(meta))
    }

    /// The clash a write to `identity` would meet, without claiming it.
    pub fn check(&self, identity: Option<FileIdentity>) -> std::io::Result<()> {
        match &self.claims {
            Some(claims) => claims
                .check(identity, &self.name)
                .map_err(std::io::Error::other),
            None => Ok(()),
        }
    }

    /// See [`DestinationClaims::release`].
    pub fn release(&self, identity: Option<FileIdentity>) {
        if let (Some(claims), Some(identity)) = (&self.claims, identity) {
            claims.release(identity, &self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> EntryName {
        EntryName::of(text, None)
    }

    #[test]
    fn a_file_is_one_names_and_a_second_name_is_the_clash() {
        let claims = DestinationClaims::new();
        assert_eq!(claims.claim(Some((1, 7)), &name("A")), Ok(()));
        assert_eq!(
            claims.claim(Some((1, 7)), &name("A")),
            Ok(()),
            "again, the same name"
        );
        let clash = claims
            .claim(Some((1, 7)), &name("a"))
            .expect_err("a second name");
        assert_eq!(clash.name, name("a"));
        assert_eq!(clash.other, name("A"));
        assert_eq!(
            clash.to_string(),
            "not copied: a is the same file as A at the destination"
        );
        // Another file, and no identity at all, are nobody's clash.
        assert_eq!(claims.claim(Some((1, 8)), &name("a")), Ok(()));
        assert_eq!(claims.claim(None, &name("b")), Ok(()));
        assert_eq!(claims.len(), 2);
    }

    #[test]
    fn two_names_of_one_text_are_two_names() {
        let claims = DestinationClaims::new();
        let first = EntryName::of("caf\u{fffd}", Some(b"caf\xe9"));
        let second = EntryName::of("caf\u{fffd}", Some(b"caf\xea"));
        claims.claim(Some((2, 1)), &first).expect("first");
        let clash = claims
            .claim(Some((2, 1)), &second)
            .expect_err("by its bytes");
        assert_eq!(clash.other.raw.as_deref(), Some(&b"caf\xe9"[..]));
    }

    #[test]
    fn of_many_claimants_at_once_exactly_one_holds_the_file() {
        let claims = Arc::new(DestinationClaims::new());
        let won: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..32)
                .map(|i| {
                    let claims = Arc::clone(&claims);
                    scope.spawn(move || claims.claim(Some((3, 3)), &name(&format!("n{i}"))).is_ok())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(won.iter().filter(|w| **w).count(), 1);
    }

    #[test]
    fn a_claim_ends_with_the_files_last_name_and_only_its_holders() {
        let claims = DestinationClaims::new();
        claims.claim(Some((4, 4)), &name("x")).unwrap();
        claims.release((4, 4), &name("y"));
        assert!(
            claims.check(Some((4, 4)), &name("y")).is_err(),
            "not y's to end"
        );
        claims.release((4, 4), &name("x"));
        assert_eq!(
            claims.claim(Some((4, 4)), &name("y")),
            Ok(()),
            "its number is free"
        );
    }

    #[test]
    fn the_clash_is_found_by_its_type_through_an_io_error_and_a_context() {
        let clash = SameFile {
            name: name("a"),
            other: name("A"),
        };
        let report =
            eyre::Report::new(std::io::Error::other(clash.clone())).wrap_err("creating /dst/a");
        assert_eq!(same_file_of(&report), Some(&clash));
        assert_eq!(
            same_file_of(&eyre::eyre!("{clash}")),
            None,
            "never by its words"
        );
    }
}
