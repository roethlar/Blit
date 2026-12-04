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

//!
//! # A later retry
//!
//! A `blit jobs retry` is a run of its own, with no claims of the run it
//! retries to meet. So that run leaves it the evidence: at its end every
//! entry that failed — at the source too, before the destination saw its
//! bytes — is looked up at the destination ([`place_at_end`]), and what
//! stood at its place is carried as a [`Place`] through the summary into the
//! run's record and its log. The retry hands each entry's place to the end
//! that writes ([`RetryPlaces`]), which holds the entry to it
//! ([`place_verdict`]): a place another name's file held is not written
//! while anything stands there; a place that was empty — or of which nothing
//! is known — is made only by a creation that fails if the name is taken;
//! and a place that held a file of the entry's own is written only while
//! what is opened there is that file ([`Claimer::claim_found`]). In doubt the
//! entry stays failed ([`PlaceRefused`]). A file's stored spelling and its
//! link count are no evidence, and nothing here reads them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The exact name an entry is vouched for under: its text, and its bytes
/// where its name is not text (contract v7, D-F) — the one key a transfer
/// knows an entry by (manifest-key-display-text).
pub use crate::entry_name::EntryName;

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

/// TRANSFER_RULINGS T2 (a later retry): what stood at a failed entry's place
/// at the destination as its run ended. Not known — not looked at, or a
/// look that could not tell — is no `Place` at all (`None` where one is
/// carried), and is read as nothing being known of the place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Nothing stood at the name.
    Empty,
    /// A file stood there that the run vouched for under no other name:
    /// this one, where the destination's system gives a file's identity.
    Own(Option<FileIdentity>),
    /// The file there is one the run vouched for under this other name.
    OtherName(EntryName),
}

/// [`Place`] in its wire form; `None` is `PLACE_KIND_NOT_KNOWN`.
pub fn place_to_wire(place: Option<&Place>) -> crate::generated::FailedPlace {
    use crate::generated::{FailedPlace, PlaceKind};
    match place {
        None => FailedPlace::default(),
        Some(Place::Empty) => FailedPlace {
            kind: PlaceKind::Empty as i32,
            ..FailedPlace::default()
        },
        Some(Place::Own(identity)) => FailedPlace {
            kind: PlaceKind::Own as i32,
            identified: identity.is_some(),
            device: identity.map_or(0, |(device, _)| device),
            file_number: identity.map_or(0, |(_, number)| number),
            ..FailedPlace::default()
        },
        Some(Place::OtherName(other)) => FailedPlace {
            kind: PlaceKind::OtherName as i32,
            other_name: other.text.clone(),
            other_name_raw: other.raw.clone().unwrap_or_default(),
            ..FailedPlace::default()
        },
    }
}

/// The inverse of [`place_to_wire`]: `None` for a place not known — and
/// for a kind this build does not know, which is no evidence either.
pub fn place_from_wire(wire: &crate::generated::FailedPlace) -> Option<Place> {
    use crate::generated::PlaceKind;
    match PlaceKind::try_from(wire.kind).ok()? {
        PlaceKind::NotKnown => None,
        PlaceKind::Empty => Some(Place::Empty),
        PlaceKind::Own => Some(Place::Own(
            wire.identified.then_some((wire.device, wire.file_number)),
        )),
        PlaceKind::OtherName => Some(Place::OtherName(EntryName {
            text: wire.other_name.clone(),
            raw: (!wire.other_name_raw.is_empty()).then(|| wire.other_name_raw.clone()),
        })),
    }
}

/// TRANSFER_RULINGS T2 (a later retry): each entry a retry sends again, by
/// its exact name, with what stood at its place when the run it retries
/// ended (`None`: nothing is known of it). An entry not listed is held to
/// nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetryPlaces {
    by_name: HashMap<EntryName, Option<Place>>,
}

impl RetryPlaces {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: EntryName, place: Option<Place>) {
        self.by_name.insert(name, place);
    }

    /// `name`'s place as the run it retries left it: `None` when the entry is
    /// not listed, `Some(None)` when it is and nothing is known of its place.
    pub fn get(&self, name: &EntryName) -> Option<Option<&Place>> {
        self.by_name.get(name).map(Option::as_ref)
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&EntryName, Option<&Place>)> {
        self.by_name
            .iter()
            .map(|(name, place)| (name, place.as_ref()))
    }

    /// The wire form (`FilterSpec.retry_places`), sorted so that one set is
    /// one encoding.
    pub fn to_wire(&self) -> Vec<crate::generated::RetryPlace> {
        let mut out: Vec<crate::generated::RetryPlace> = self
            .by_name
            .iter()
            .map(|(name, place)| crate::generated::RetryPlace {
                relative_path: name.text.clone(),
                raw_relative_path: name.raw.clone().unwrap_or_default(),
                place: Some(place_to_wire(place.as_ref())),
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.relative_path, &a.raw_relative_path).cmp(&(&b.relative_path, &b.raw_relative_path))
        });
        out
    }

    /// The inverse of [`to_wire`](Self::to_wire).
    pub fn from_wire(wire: &[crate::generated::RetryPlace]) -> Self {
        let mut places = Self::new();
        for entry in wire {
            let raw =
                (!entry.raw_relative_path.is_empty()).then(|| entry.raw_relative_path.clone());
            places.insert(
                EntryName {
                    text: entry.relative_path.clone(),
                    raw,
                },
                entry.place.as_ref().and_then(place_from_wire),
            );
        }
        places
    }
}

/// What a retried entry's writer is held to, as the diff found its place
/// ([`place_verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceRule {
    /// Nothing stands there: the writer makes the name by a creation that
    /// fails if it is taken, and writes nothing that stands there.
    Make,
    /// This file stands there and is the entry's own: the writer writes it
    /// only while what it opens there is this file.
    File(FileIdentity),
    /// Written as any entry is — a place of the entry's own where no
    /// identity is given (a system that gives none: as before T2).
    Free,
}

/// Why a retried entry was not written: what stands at its place is not
/// shown to be its own. In doubt the entry stays failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceRefusal {
    /// The run it retries found the place empty, and something stands
    /// there now.
    CameSince,
    /// Nothing is known of the place as that run ended — a record from
    /// before this was kept, or a look that could not tell — and something
    /// stands there.
    NotKnown,
    /// That run found a file of the entry's own there, and the file there
    /// now is another.
    NotItsOwn,
}

/// [`PlaceRefusal`] for one entry, as an error a writer or the diff fails
/// the entry with. Its words are for people; nothing reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceRefused {
    pub name: EntryName,
    pub why: PlaceRefusal,
}

impl std::fmt::Display for PlaceRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.why {
            PlaceRefusal::CameSince => {
                "something stands at the destination that was not there when the run this \
                 retries ended"
            }
            PlaceRefusal::NotKnown => {
                "something stands at the destination, and the run this retries kept no account \
                 of what stood there"
            }
            PlaceRefusal::NotItsOwn => {
                "the file at the destination is not the one that stood there when the run this \
                 retries ended"
            }
        };
        write!(
            f,
            "not copied: {what}; a retry does not write over it — copy {} again to replace it",
            self.name.shown()
        )
    }
}

impl std::error::Error for PlaceRefused {}

/// What a retry does with one entry, by what the run it retries left of its
/// place (`fact`: `None` when nothing is known) and what the diff finds
/// there now: whether anything `stands` at the name, the file's `identity`
/// where it is a file and the system gives one, and the name this run's own
/// claims hold that file under (`holder`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceVerdict {
    /// Go on, the writer held to this rule.
    Rule(PlaceRule),
    /// The place another name's file held still holds something: the clash,
    /// not written.
    Clash(SameFile),
    /// Not shown to be the entry's own: not written.
    Refused(PlaceRefused),
}

/// TRANSFER_RULINGS T2 (a later retry): the one rule — see [`PlaceVerdict`].
/// A file this run's own claims hold under the entry's name is its own,
/// whatever the run before found (a partial an earlier pass of this run
/// made); one they hold under another name is left to the claims, which make
/// it the clash.
pub fn place_verdict(
    name: &EntryName,
    fact: Option<&Place>,
    stands: bool,
    identity: Option<FileIdentity>,
    holder: Option<&EntryName>,
) -> PlaceVerdict {
    if !stands {
        return PlaceVerdict::Rule(PlaceRule::Make);
    }
    if holder.is_some() {
        return PlaceVerdict::Rule(identity.map_or(PlaceRule::Free, PlaceRule::File));
    }
    let refused = |why| {
        PlaceVerdict::Refused(PlaceRefused {
            name: name.clone(),
            why,
        })
    };
    match fact {
        Some(Place::OtherName(other)) => PlaceVerdict::Clash(SameFile {
            name: name.clone(),
            other: other.clone(),
        }),
        Some(Place::Empty) => refused(PlaceRefusal::CameSince),
        None => refused(PlaceRefusal::NotKnown),
        Some(Place::Own(Some(own))) => match identity {
            Some(now) if now == *own => PlaceVerdict::Rule(PlaceRule::File(now)),
            _ => refused(PlaceRefusal::NotItsOwn),
        },
        // A destination that gives no identity said a file was there: it
        // is written as before T2, where nothing can be compared.
        Some(Place::Own(None)) => match identity {
            None => PlaceVerdict::Rule(PlaceRule::Free),
            Some(_) => refused(PlaceRefusal::NotItsOwn),
        },
    }
}

/// TRANSFER_RULINGS T2 (a later retry): what stands at a failed entry's
/// place `path` (`None`: it could not be resolved) as the run ends. `fact`
/// is what the run this one retries left of it, when this run is a retry
/// that was given one for the entry (`Some(None)`: nothing was known).
/// Blocking: one look at the name, one through it.
///
/// A file this run's claims hold under another name is that name's
/// ([`Place::OtherName`]); one they hold under this entry's name is its own.
/// Any other file is the entry's own in a run that is no retry of it — the
/// run's claims are all there is — but in a retry only where it is the file
/// the run before found there: anything else come to the place since is not
/// known, and the next retry stays off it. A place another name's file held,
/// still occupied, stays that name's. A directory there, a link that leads
/// nowhere, or a look that fails, is not known.
pub fn place_at_end(
    path: Option<&std::path::Path>,
    name: &EntryName,
    claims: &DestinationClaims,
    fact: Option<Option<&Place>>,
) -> Option<Place> {
    let path = path?;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Place::Empty),
        Err(_) => return None,
        Ok(_) => {}
    }
    let found = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let identity = identity_of(&found);
    if let Some(holder) = identity.and_then(|identity| claims.holder(identity)) {
        return Some(if &holder == name {
            Place::Own(identity)
        } else {
            Place::OtherName(holder)
        });
    }
    match fact {
        None => Some(Place::Own(identity)),
        Some(Some(Place::OtherName(other))) => Some(Place::OtherName(other.clone())),
        Some(Some(Place::Own(Some(own)))) if identity == Some(*own) => Some(Place::Own(identity)),
        Some(Some(Place::Own(None))) if identity.is_none() => Some(Place::Own(None)),
        Some(_) => None,
    }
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
    /// TRANSFER_RULINGS T2 (a later retry): the rule each retried entry's
    /// writer holds to, as the diff found its place — set only in a retry,
    /// and asked of a writer only while any is set.
    rules: Mutex<HashMap<EntryName, PlaceRule>>,
    any_rule: AtomicBool,
    /// TREE_FIDELITY D5 (slice 5): the filesystems the run found to make no
    /// links — each asked once a run, by the first link it would make there:
    /// every later one there fails in that kind, unasked. Ledger F105
    /// (`tf-5l`): each known by the device of the directory a making was
    /// refused in — a fact of that filesystem, as the asking before a file
    /// is removed already is — so that a destination spanning filesystems
    /// gets its links on the others; `None`, a refusal whose device could
    /// not be told, holds for the whole run, as every refusal once did.
    links_refused: Mutex<std::collections::HashSet<Option<u64>>>,
}

impl DestinationClaims {
    pub fn new() -> Self {
        Self::default()
    }

    /// TREE_FIDELITY D5 (slice 5): whether the run has found any filesystem
    /// of its destination to make no links.
    pub fn refuses_links(&self) -> bool {
        !self.links_refused().is_empty()
    }

    /// The filesystems the run has found to make no links, by device
    /// (`tf-5l`; `None`: one whose device could not be told).
    pub fn links_refused(&self) -> std::collections::HashSet<Option<u64>> {
        self.links_refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The run has found that the filesystem of `device` makes no links
    /// (`None`: whose device could not be told — then none of its
    /// destination's, for the rest of the run).
    pub fn note_links_refused_on(&self, device: Option<u64>) {
        self.links_refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(device);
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

    /// TRANSFER_RULINGS T2 (a later retry): hold `name`'s writer to `rule`.
    pub fn set_rule(&self, name: &EntryName, rule: PlaceRule) {
        self.rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.clone(), rule);
        self.any_rule.store(true, Ordering::Release);
    }

    /// The rule `name`'s writer holds to, if a retry set one.
    pub fn rule(&self, name: &EntryName) -> Option<PlaceRule> {
        if !self.any_rule.load(Ordering::Acquire) {
            return None;
        }
        self.rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .copied()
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

    /// TRANSFER_RULINGS T2 (a later retry): the rule a retry's diff set for
    /// this entry's writer, if any.
    pub fn rule(&self) -> Option<PlaceRule> {
        self.claims
            .as_ref()
            .and_then(|claims| claims.rule(&self.name))
    }

    /// Whether this entry's writer must make its name by a creation that
    /// fails if the name is taken — a retry whose diff found nothing there.
    pub fn must_make(&self) -> bool {
        self.rule() == Some(PlaceRule::Make)
    }

    /// Claim a file the writer FOUND standing at the name — opened, not
    /// made by it — holding it first to the rule a retry set: a writer that
    /// had to make the name finds nothing there, and one that may write only
    /// the entry's own file writes no other (one this run's claims already
    /// hold under this name is its own). Refused, the error carries
    /// [`PlaceRefused`], and nothing of the file is changed.
    pub fn claim_found(&self, identity: Option<FileIdentity>) -> std::io::Result<()> {
        let refused = |why| {
            std::io::Error::other(PlaceRefused {
                name: self.name.clone(),
                why,
            })
        };
        match self.rule() {
            Some(PlaceRule::Make) => return Err(refused(PlaceRefusal::CameSince)),
            Some(PlaceRule::File(own)) if identity != Some(own) => {
                let mine = match (&self.claims, identity) {
                    (Some(claims), Some(identity)) => {
                        claims.holder(identity).as_ref() == Some(&self.name)
                    }
                    _ => false,
                };
                if !mine {
                    return Err(refused(PlaceRefusal::NotItsOwn));
                }
            }
            _ => {}
        }
        self.claim(identity)
    }

    /// [`claim_found`](Self::claim_found) from a look at the file found.
    pub fn claim_found_looked(&self, meta: &std::fs::Metadata) -> std::io::Result<()> {
        self.claim_found(identity_of(meta))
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

    // -----------------------------------------------------------------
    // TRANSFER_RULINGS T2 (a later retry)
    // -----------------------------------------------------------------

    /// The one rule, case by case: nothing standing is made; a place another
    /// name's file held is that clash while anything stands there; one found
    /// empty, or of which nothing is known, is refused once something
    /// stands; one that held the entry's own file is written only while that
    /// file is there; a file this run's claims hold is left to them.
    #[test]
    fn a_retry_holds_each_entry_to_what_its_run_found_at_its_place() {
        let a = name("a");
        let other = Place::OtherName(name("A"));
        let own = Place::Own(Some((9, 1)));
        for fact in [
            None,
            Some(&Place::Empty),
            Some(&own),
            Some(&other),
            Some(&Place::Own(None)),
        ] {
            assert_eq!(
                place_verdict(&a, fact, false, None, None),
                PlaceVerdict::Rule(PlaceRule::Make),
                "{fact:?}: nothing stands, so it is made"
            );
        }
        assert_eq!(
            place_verdict(&a, Some(&other), true, Some((9, 2)), None),
            PlaceVerdict::Clash(SameFile {
                name: name("a"),
                other: name("A"),
            })
        );
        let refused = |why| {
            PlaceVerdict::Refused(PlaceRefused {
                name: name("a"),
                why,
            })
        };
        assert_eq!(
            place_verdict(&a, Some(&Place::Empty), true, Some((9, 2)), None),
            refused(PlaceRefusal::CameSince)
        );
        assert_eq!(
            place_verdict(&a, None, true, Some((9, 2)), None),
            refused(PlaceRefusal::NotKnown)
        );
        assert_eq!(
            place_verdict(&a, Some(&own), true, Some((9, 2)), None),
            refused(PlaceRefusal::NotItsOwn)
        );
        assert_eq!(
            place_verdict(&a, Some(&own), true, Some((9, 1)), None),
            PlaceVerdict::Rule(PlaceRule::File((9, 1)))
        );
        assert_eq!(
            place_verdict(&a, Some(&Place::Own(None)), true, None, None),
            PlaceVerdict::Rule(PlaceRule::Free),
            "no identity to compare: as before"
        );
        // A file this run's claims hold is theirs to judge: the entry's own,
        // or the clash the claim then meets.
        assert_eq!(
            place_verdict(
                &a,
                Some(&Place::Empty),
                true,
                Some((9, 3)),
                Some(&name("a"))
            ),
            PlaceVerdict::Rule(PlaceRule::File((9, 3)))
        );
        // Its words name the entry and say what to do; nothing reads them.
        let said = PlaceRefused {
            name: name("d/a"),
            why: PlaceRefusal::CameSince,
        }
        .to_string();
        assert!(said.starts_with("not copied: "), "{said}");
        assert!(said.contains("copy d/a again"), "{said}");
    }

    /// The writer's second look: held to `Make`, it writes nothing it finds;
    /// held to a file, it writes that file only — or one this run already
    /// holds under the entry's name — and claims it; held to nothing, it
    /// claims as before.
    #[test]
    fn a_writer_held_to_its_rule_writes_only_what_is_shown_its_own() {
        let claims = Arc::new(DestinationClaims::new());
        let made = Claimer::new(Some(&claims), "made", None);
        claims.set_rule(made.name(), PlaceRule::Make);
        assert!(made.must_make());
        let error = made
            .claim_found(Some((5, 1)))
            .expect_err("found where it must make");
        let refused = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<PlaceRefused>())
            .expect("the refusal, by its type");
        assert_eq!(refused.why, PlaceRefusal::CameSince);
        assert!(claims.holder((5, 1)).is_none(), "nothing claimed");

        let kept = Claimer::new(Some(&claims), "kept", None);
        claims.set_rule(kept.name(), PlaceRule::File((5, 2)));
        assert!(!kept.must_make());
        let error = kept.claim_found(Some((5, 3))).expect_err("another file");
        assert_eq!(
            error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<PlaceRefused>())
                .map(|refused| refused.why),
            Some(PlaceRefusal::NotItsOwn)
        );
        kept.claim_found(Some((5, 2))).expect("its own");
        assert_eq!(claims.holder((5, 2)), Some(name("kept")));
        // A file it made itself is claimed without the rule.
        kept.claim(Some((5, 4))).expect("made");
        kept.claim_found(Some((5, 4)))
            .expect("held already under its name");

        let free = Claimer::new(Some(&claims), "free", None);
        assert_eq!(free.rule(), None);
        free.claim_found(Some((5, 5))).expect("no rule: as before");
    }

    /// What a run's end finds at a failed entry's place, by what the file
    /// is: nothing; a file claimed under another name; one claimed under its
    /// own; one claimed by none — its own in a run that retries nothing, and
    /// in a retry only if it is the file the run before found there.
    #[cfg(unix)]
    #[test]
    fn a_failed_entrys_place_is_looked_at_by_what_the_file_is() {
        let dir = tempfile::tempdir().unwrap();
        let claims = DestinationClaims::new();
        let at = |file: &str| dir.path().join(file);
        assert_eq!(
            place_at_end(Some(&at("absent")), &name("absent"), &claims, None),
            Some(Place::Empty)
        );
        std::fs::write(at("won"), b"won").unwrap();
        std::fs::hard_link(at("won"), at("lost")).unwrap();
        let won = identity_of(&std::fs::metadata(at("won")).unwrap());
        claims.claim(won, &name("won")).unwrap();
        assert_eq!(
            place_at_end(Some(&at("lost")), &name("lost"), &claims, None),
            Some(Place::OtherName(name("won"))),
            "a link to the winner is the winner's"
        );
        assert_eq!(
            place_at_end(Some(&at("won")), &name("won"), &claims, None),
            Some(Place::Own(won))
        );
        std::fs::write(at("plain"), b"plain").unwrap();
        let plain = identity_of(&std::fs::metadata(at("plain")).unwrap());
        assert_eq!(
            place_at_end(Some(&at("plain")), &name("plain"), &claims, None),
            Some(Place::Own(plain))
        );
        let own = Place::Own(plain);
        assert_eq!(
            place_at_end(
                Some(&at("plain")),
                &name("plain"),
                &claims,
                Some(Some(&own))
            ),
            Some(Place::Own(plain)),
            "the file the run before found"
        );
        assert_eq!(
            place_at_end(
                Some(&at("plain")),
                &name("plain"),
                &claims,
                Some(Some(&Place::Empty))
            ),
            None,
            "come there since: not known"
        );
        assert_eq!(
            place_at_end(Some(&at("plain")), &name("plain"), &claims, Some(None)),
            None
        );
        let theirs = Place::OtherName(name("Plain"));
        assert_eq!(
            place_at_end(
                Some(&at("plain")),
                &name("plain"),
                &claims,
                Some(Some(&theirs))
            ),
            Some(theirs.clone()),
            "still occupied: still that name's"
        );
        std::fs::create_dir(at("folder")).unwrap();
        assert_eq!(
            place_at_end(Some(&at("folder")), &name("folder"), &claims, None),
            None,
            "a directory there is not known"
        );
        assert_eq!(place_at_end(None, &name("x"), &claims, None), None);
    }

    /// A place, and a retry's list of them, travel and come back as they
    /// are — a name that is not text by its bytes; a kind this build does
    /// not know is no evidence.
    #[test]
    fn places_travel_as_they_are() {
        for place in [
            None,
            Some(Place::Empty),
            Some(Place::Own(None)),
            Some(Place::Own(Some((u64::MAX, 7)))),
            Some(Place::OtherName(EntryName::of(
                "caf\u{fffd}",
                Some(b"caf\xe9"),
            ))),
        ] {
            assert_eq!(place_from_wire(&place_to_wire(place.as_ref())), place);
        }
        let unknown = crate::generated::FailedPlace {
            kind: 99,
            ..Default::default()
        };
        assert_eq!(place_from_wire(&unknown), None);
        let mut places = RetryPlaces::new();
        places.insert(name("a"), Some(Place::Empty));
        places.insert(EntryName::of("b\u{fffd}", Some(b"b\xff")), None);
        places.insert(name("c"), Some(Place::OtherName(name("C"))));
        let back = RetryPlaces::from_wire(&places.to_wire());
        assert_eq!(back, places);
        assert_eq!(back.get(&name("a")), Some(Some(&Place::Empty)));
        assert_eq!(
            back.get(&EntryName::of("b\u{fffd}", Some(b"b\xff"))),
            Some(None)
        );
        assert_eq!(
            back.get(&name("b\u{fffd}")),
            None,
            "by its bytes, not its text"
        );
    }
}
