//! What a transfer does not carry (TREE_FIDELITY D9, D10; slice 4).
//!
//! A transfer carries files and directories. Everything else its source's
//! walk meets below the root — a symbolic link (until links are carried), a
//! FIFO, a socket, a device, what the system has no name for — is NOT
//! carried, and is no longer passed over in silence: it is counted by what
//! it is, a kind that is a field and never read from words (D-2026-11-24-1);
//! said, on every route; and makes the exit status 2. An entry counts when
//! the run's selection takes it by its name (D4: a link or a special file is
//! filtered by its name as a file is; sizes and ages take none of them).
//!
//! What is not carried also PROTECTS: on a `mirror`, what stands at the
//! destination at such an entry's name — whatever it is, with everything in
//! it, and every directory on the way to it — is not deleted, under either
//! delete scope. So every name travels to the destination exactly — its
//! bytes where it is not text — in frames bounded each, as many as it takes
//! (`ManifestNotCarried`), and none is dropped as a report's sample may be.
//! A directory the source has and does not carry (the filter left nothing
//! of it, or it holds only what is not carried) travels with them on a
//! mirror, so its counterpart is not removed for being empty
//! ([`KeptDirectory`]).
//!
//! This module holds the kinds and their counts, what a source's walk
//! records ([`PassedOver`]), the frames, and what a destination keeps of
//! them ([`NotCarriedAtDestination`]).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::generated::{KeptDirectory, ManifestNotCarried, NotCarriedCount, NotCarriedEntry};

/// What an entry not carried is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotCarriedKind {
    /// A symbolic link (on Windows, any reparse point the system reads as a
    /// link: a junction among them). Not carried until links are.
    Link,
    Fifo,
    Socket,
    CharDevice,
    BlockDevice,
    /// What the source's system has no name for here.
    Other,
}

impl NotCarriedKind {
    /// Every kind, in the order they are said.
    pub const ALL: [Self; 6] = [
        Self::Link,
        Self::Fifo,
        Self::Socket,
        Self::CharDevice,
        Self::BlockDevice,
        Self::Other,
    ];

    /// The kind of an entry a walk listed as `kind`, or `None` for what is
    /// carried (a file, a directory).
    pub fn of_listed(kind: crate::listing::Kind) -> Option<Self> {
        use crate::listing::Kind;
        Some(match kind {
            Kind::File | Kind::Directory => return None,
            Kind::Link => Self::Link,
            Kind::Fifo => Self::Fifo,
            Kind::Socket => Self::Socket,
            Kind::CharDevice => Self::CharDevice,
            Kind::BlockDevice => Self::BlockDevice,
            Kind::Other => Self::Other,
        })
    }

    /// The kind as the wire carries it.
    pub fn to_wire(self) -> crate::generated::NotCarriedKind {
        use crate::generated::NotCarriedKind as Wire;
        match self {
            Self::Link => Wire::Link,
            Self::Fifo => Wire::Fifo,
            Self::Socket => Wire::Socket,
            Self::CharDevice => Wire::CharDevice,
            Self::BlockDevice => Wire::BlockDevice,
            Self::Other => Wire::Other,
        }
    }

    /// The kind a wire value names, or `None` for one this contract does not
    /// have (0 among them) — a peer's breach of it.
    pub fn from_wire(kind: i32) -> Option<Self> {
        use crate::generated::NotCarriedKind as Wire;
        Some(match Wire::try_from(kind).ok()? {
            Wire::Unspecified => return None,
            Wire::Link => Self::Link,
            Wire::Fifo => Self::Fifo,
            Wire::Socket => Self::Socket,
            Wire::CharDevice => Self::CharDevice,
            Wire::BlockDevice => Self::BlockDevice,
            Wire::Other => Self::Other,
        })
    }

    /// The word `--json`, a job record and a log give it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Fifo => "fifo",
            Self::Socket => "socket",
            Self::CharDevice => "char_device",
            Self::BlockDevice => "block_device",
            Self::Other => "other",
        }
    }

    /// The kind said to a person.
    pub fn said(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Fifo => "FIFO",
            Self::Socket => "socket",
            Self::CharDevice => "character device",
            Self::BlockDevice => "block device",
            Self::Other => "other",
        }
    }
}

/// How many entries of each kind were not carried. Counts are exact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotCarriedCounts {
    pub link: u64,
    pub fifo: u64,
    pub socket: u64,
    pub char_device: u64,
    pub block_device: u64,
    pub other: u64,
}

impl NotCarriedCounts {
    fn slot(&mut self, kind: NotCarriedKind) -> &mut u64 {
        match kind {
            NotCarriedKind::Link => &mut self.link,
            NotCarriedKind::Fifo => &mut self.fifo,
            NotCarriedKind::Socket => &mut self.socket,
            NotCarriedKind::CharDevice => &mut self.char_device,
            NotCarriedKind::BlockDevice => &mut self.block_device,
            NotCarriedKind::Other => &mut self.other,
        }
    }

    /// How many of `kind`.
    pub fn of(&self, kind: NotCarriedKind) -> u64 {
        match kind {
            NotCarriedKind::Link => self.link,
            NotCarriedKind::Fifo => self.fifo,
            NotCarriedKind::Socket => self.socket,
            NotCarriedKind::CharDevice => self.char_device,
            NotCarriedKind::BlockDevice => self.block_device,
            NotCarriedKind::Other => self.other,
        }
    }

    /// One more of `kind`.
    pub fn add(&mut self, kind: NotCarriedKind) {
        let slot = self.slot(kind);
        *slot = slot.saturating_add(1);
    }

    /// `other`'s counts added to these.
    pub fn add_all(&mut self, other: &Self) {
        for kind in NotCarriedKind::ALL {
            let slot = self.slot(kind);
            *slot = slot.saturating_add(other.of(kind));
        }
    }

    /// Every entry not carried, of whatever kind.
    pub fn total(&self) -> u64 {
        NotCarriedKind::ALL
            .iter()
            .fold(0u64, |sum, kind| sum.saturating_add(self.of(*kind)))
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Each kind of which there is one at least, with its count, in the
    /// order they are said.
    pub fn by_kind(&self) -> impl Iterator<Item = (NotCarriedKind, u64)> + '_ {
        NotCarriedKind::ALL
            .into_iter()
            .map(|kind| (kind, self.of(kind)))
            .filter(|(_, count)| *count > 0)
    }

    /// The counts as the wire carries them: each kind of which there is one
    /// at least, once.
    pub fn to_wire(&self) -> Vec<NotCarriedCount> {
        self.by_kind()
            .map(|(kind, count)| NotCarriedCount {
                kind: kind.to_wire() as i32,
                count,
            })
            .collect()
    }

    /// The counts a wire summary carries. A kind this build does not know
    /// is counted as `other`: a count is never dropped.
    pub fn from_wire(counts: &[NotCarriedCount]) -> Self {
        let mut all = Self::default();
        for count in counts {
            let kind = NotCarriedKind::from_wire(count.kind).unwrap_or(NotCarriedKind::Other);
            let slot = all.slot(kind);
            *slot = slot.saturating_add(count.count);
        }
        all
    }

    /// The counts for a person: `2 (1 FIFO, 1 socket)`.
    pub fn said(&self) -> String {
        let kinds: Vec<String> = self
            .by_kind()
            .map(|(kind, count)| format!("{count} {}", kind.said()))
            .collect();
        format!("{} ({})", self.total(), kinds.join(", "))
    }
}

/// TREE_FIDELITY D10 (slice 4): what a source's walk records of what it did
/// not carry, for its session to send (`ManifestNotCarried`): each entry it
/// met and did not carry that the run selects by name, with its kind; and
/// each directory it read whole and did not carry, which a mirror keeps.
/// Complete once the walk has ended; taken whole, once.
#[derive(Debug, Default)]
pub struct PassedOver(parking_lot::Mutex<Recorded>);

#[derive(Debug, Default)]
struct Recorded {
    entries: Vec<(PathBuf, NotCarriedKind)>,
    directories: Vec<PathBuf>,
}

impl PassedOver {
    /// The entry `rel` below the root, of `kind`, was not carried.
    pub(crate) fn not_carried(&self, rel: &Path, kind: NotCarriedKind) {
        self.0.lock().entries.push((rel.to_path_buf(), kind));
    }

    /// The directory `rel` below the root was read whole and not carried.
    pub(crate) fn directory_kept(&self, rel: &Path) {
        self.0.lock().directories.push(rel.to_path_buf());
    }

    /// Everything recorded, in the wire's form, leaving nothing behind.
    pub fn take(&self) -> (Vec<NotCarriedEntry>, Vec<KeptDirectory>) {
        let recorded = std::mem::take(&mut *self.0.lock());
        let entries = recorded
            .entries
            .into_iter()
            .map(|(rel, kind)| NotCarriedEntry {
                relative_path: crate::path_posix::relative_path_to_posix(&rel),
                raw_relative_path: crate::raw_name::raw_relative_bytes(&rel),
                kind: kind.to_wire() as i32,
            })
            .collect();
        let directories = recorded
            .directories
            .into_iter()
            .map(|rel| KeptDirectory {
                relative_path: crate::path_posix::relative_path_to_posix(&rel),
                raw_relative_path: crate::raw_name::raw_relative_bytes(&rel),
            })
            .collect();
        (entries, directories)
    }
}

/// Ceiling on one `ManifestNotCarried` frame's encoded names: the set
/// scales with what the source holds, so it rides as many frames as it
/// needs, each far below tonic's 4 MiB frame decode limit — the
/// `ManifestPruned` discipline.
pub const MAX_NOT_CARRIED_FRAME_BYTES: usize = 1024 * 1024;

/// What one name costs a frame: its text and bytes, their tags and length
/// prefixes, the entry's kind and its own tag and length (at most 16).
fn cost(text: &str, raw: Option<&[u8]>) -> usize {
    text.len() + raw.map_or(0, <[u8]>::len) + 16
}

/// `entries` and `directories` split into frames of at most
/// [`MAX_NOT_CARRIED_FRAME_BYTES`] of names each (a name longer than that
/// rides alone), in order; none for nothing.
pub fn frames(
    entries: Vec<NotCarriedEntry>,
    directories: Vec<KeptDirectory>,
) -> Vec<ManifestNotCarried> {
    let mut frames = Vec::new();
    let mut current = ManifestNotCarried::default();
    let mut bytes = 0usize;
    let mut room = |current: &mut ManifestNotCarried, bytes: &mut usize, needed: usize| {
        if (!current.entries.is_empty() || !current.kept_directories.is_empty())
            && *bytes + needed > MAX_NOT_CARRIED_FRAME_BYTES
        {
            frames.push(std::mem::take(current));
            *bytes = 0;
        }
        *bytes += needed;
    };
    for entry in entries {
        room(
            &mut current,
            &mut bytes,
            cost(&entry.relative_path, entry.raw_relative_path.as_deref()),
        );
        current.entries.push(entry);
    }
    for directory in directories {
        room(
            &mut current,
            &mut bytes,
            cost(
                &directory.relative_path,
                directory.raw_relative_path.as_deref(),
            ),
        );
        current.kept_directories.push(directory);
    }
    if !current.entries.is_empty() || !current.kept_directories.is_empty() {
        frames.push(current);
    }
    frames
}

/// At most this many entries not carried are named in a summary — a sample
/// for people, as the failure report's 64; the counts are exact, and the
/// destination's log of the run names every one.
pub const MAX_NOT_CARRIED_NAMED: usize = 64;

/// And at most this many bytes of their names: with every other list of a
/// summary at its ceiling the summary must still fit its frame with room to
/// spare (`delegated_summary`'s guard).
pub const MAX_WIRE_NOT_CARRIED_NAMED_BYTES: usize = 16 * 1024;

/// What a frame of names cannot be: why the destination refuses it, as a
/// protocol violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breach(pub String);

/// The name a frame gives one entry, held to exactly the rules a manifest
/// entry's name is — the session's own validators
/// ([`crate::path_safety::validate_wire_name`]: the text, or the bytes
/// where it carries them, which win), so a rule added there reaches these
/// too — and never the root itself.
///
/// A destination that cannot store a name's bytes refuses every name
/// carried by its bytes; such a name cannot stand there, which is no breach
/// of the peer's, and it is held to the same rules by the text its bytes
/// read as (the same `/`, `..`, NUL and Windows forms, which are text).
fn checked_name(text: &str, raw: Option<&[u8]>) -> Result<(), Breach> {
    if text.is_empty() && raw.is_none_or(<[u8]>::is_empty) {
        return Err(Breach(
            "a name not carried that names the source's own root".to_string(),
        ));
    }
    let held = match raw {
        Some(raw) if crate::raw_name::destination_can_store_raw_names() => {
            crate::path_safety::validate_wire_name(text, Some(raw))
        }
        Some(raw) => crate::path_safety::validate_wire_name(&String::from_utf8_lossy(raw), None),
        None => crate::path_safety::validate_wire_name(text, None),
    };
    held.map(drop)
        .map_err(|error| Breach(format!("a name not carried is no relative path: {error:#}")))
}

/// TREE_FIDELITY D9, D10 (slice 4): what a destination keeps of the
/// `ManifestNotCarried` frames it is sent — the counts, by kind; a sample
/// of the names for the summary; and, on a mirror, every name, exactly, to
/// protect what stands at it.
#[derive(Debug, Default)]
pub(crate) struct NotCarriedAtDestination {
    pub(crate) counts: NotCarriedCounts,
    named: Vec<NotCarriedEntry>,
    named_bytes: usize,
    named_truncated: bool,
    /// Every name not carried that is text — on a mirror only.
    pub(crate) protected: Vec<String>,
    /// And every one that is not, by its bytes.
    pub(crate) protected_raw: Vec<crate::mirror_planner::RawNamedEntry>,
    /// Every directory the source has and did not carry — on a mirror only.
    pub(crate) kept_directories: Vec<String>,
    pub(crate) kept_directories_raw: Vec<crate::mirror_planner::RawNamedEntry>,
}

impl NotCarriedAtDestination {
    /// Take one frame: each entry counted by its kind, named in the sample
    /// while it has room, and — `mirror` — kept by its exact name. A kind
    /// this contract does not have, a name that is no relative path below
    /// the root, and a kept directory on a session that does not mirror are
    /// the peer's breach. `each` is told every entry taken, for a log.
    pub(crate) fn take(
        &mut self,
        frame: ManifestNotCarried,
        mirror: bool,
        mut each: impl FnMut(&NotCarriedEntry, NotCarriedKind),
    ) -> Result<(), Breach> {
        if !mirror && !frame.kept_directories.is_empty() {
            return Err(Breach(
                "directories kept on a session that does not mirror".to_string(),
            ));
        }
        for entry in frame.entries {
            let Some(kind) = NotCarriedKind::from_wire(entry.kind) else {
                return Err(Breach(format!(
                    "an entry not carried of a kind this contract does not have ({})",
                    entry.kind
                )));
            };
            checked_name(&entry.relative_path, entry.raw_relative_path.as_deref())?;
            self.counts.add(kind);
            each(&entry, kind);
            if mirror {
                match &entry.raw_relative_path {
                    Some(raw) => self
                        .protected_raw
                        .push(crate::mirror_planner::RawNamedEntry {
                            text: entry.relative_path.clone(),
                            raw: raw.clone(),
                        }),
                    None => self.protected.push(entry.relative_path.clone()),
                }
            }
            self.name(entry);
        }
        for directory in frame.kept_directories {
            checked_name(
                &directory.relative_path,
                directory.raw_relative_path.as_deref(),
            )?;
            match directory.raw_relative_path {
                Some(raw) => self
                    .kept_directories_raw
                    .push(crate::mirror_planner::RawNamedEntry {
                        text: directory.relative_path,
                        raw,
                    }),
                None => self.kept_directories.push(directory.relative_path),
            }
        }
        Ok(())
    }

    /// `entry` in the summary's sample, where it has room.
    fn name(&mut self, entry: NotCarriedEntry) {
        if self.named_truncated {
            return;
        }
        let cost = cost(&entry.relative_path, entry.raw_relative_path.as_deref());
        if self.named.len() >= MAX_NOT_CARRIED_NAMED
            || self.named_bytes + cost > MAX_WIRE_NOT_CARRIED_NAMED_BYTES
        {
            self.named_truncated = true;
            return;
        }
        self.named_bytes += cost;
        self.named.push(entry);
    }

    /// The sample of names, and whether it could not hold them all.
    pub(crate) fn named(&self) -> (Vec<NotCarriedEntry>, bool) {
        (self.named.clone(), self.named_truncated)
    }

    /// What a mirror's deletions are to keep, taken: every name not carried
    /// and every directory kept, each exact.
    pub(crate) fn take_protection(&mut self) -> Protection {
        Protection {
            names: std::mem::take(&mut self.protected),
            names_raw: std::mem::take(&mut self.protected_raw),
            kept_directories: std::mem::take(&mut self.kept_directories),
            kept_directories_raw: std::mem::take(&mut self.kept_directories_raw),
        }
    }
}

/// TREE_FIDELITY D9, D10 (slice 4): what a mirror's deletions keep for what
/// the source did not carry. Each name not carried protects what stands at
/// it — an entry, everything in it, every directory on the way to it — as a
/// failed entry's name does; each directory kept is kept itself, with every
/// directory on the way to it, and what is in it is judged as ever. Names
/// are paired with the destination's own spellings of them where it holds
/// them under another (a disk that folds case: `fifo` for `Fifo`).
#[derive(Debug, Default, Clone)]
pub(crate) struct Protection {
    pub(crate) names: Vec<String>,
    pub(crate) names_raw: Vec<crate::mirror_planner::RawNamedEntry>,
    pub(crate) kept_directories: Vec<String>,
    pub(crate) kept_directories_raw: Vec<crate::mirror_planner::RawNamedEntry>,
}

impl Protection {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.names_raw.is_empty()
            && self.kept_directories.is_empty()
            && self.kept_directories_raw.is_empty()
    }
}

/// One name not carried, as a summary names it: its text, its bytes where
/// it is not text, and its kind — `None` where the kind is one this build
/// does not know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedNotCarried {
    pub name: crate::claims::EntryName,
    pub kind: Option<NotCarriedKind>,
}

/// A summary's sample of names, as people are shown it.
pub fn named_from_wire(named: &[NotCarriedEntry]) -> Vec<NamedNotCarried> {
    named
        .iter()
        .map(|entry| NamedNotCarried {
            name: crate::claims::EntryName::owned(
                entry.relative_path.clone(),
                entry.raw_relative_path.clone(),
            ),
            kind: NotCarriedKind::from_wire(entry.kind),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;

    fn entry(path: &str, kind: NotCarriedKind) -> NotCarriedEntry {
        NotCarriedEntry {
            relative_path: path.to_string(),
            raw_relative_path: None,
            kind: kind.to_wire() as i32,
        }
    }

    /// Counted by kind, the counts exact, and back from the wire as they
    /// went; a kind this build does not know is counted, as `other`.
    #[test]
    fn counts_are_by_kind_and_survive_the_wire() {
        let mut counts = NotCarriedCounts::default();
        for kind in [
            NotCarriedKind::Fifo,
            NotCarriedKind::Fifo,
            NotCarriedKind::Socket,
            NotCarriedKind::Link,
        ] {
            counts.add(kind);
        }
        assert_eq!(counts.total(), 4);
        assert_eq!(counts.said(), "4 (1 link, 2 FIFO, 1 socket)");
        let wire = counts.to_wire();
        assert_eq!(wire.len(), 3, "each kind once, none of 0");
        assert_eq!(NotCarriedCounts::from_wire(&wire), counts);
        let unknown = NotCarriedCounts::from_wire(&[NotCarriedCount { kind: 99, count: 5 }]);
        assert_eq!(unknown.other, 5);
        for kind in NotCarriedKind::ALL {
            assert_eq!(NotCarriedKind::from_wire(kind.to_wire() as i32), Some(kind));
        }
        assert_eq!(NotCarriedKind::from_wire(0), None, "0 is never a kind");
    }

    /// Every name rides a frame, in order, none dropped, each frame bounded
    /// far below the decode limit — ten thousand names cross a frame's
    /// bound and ride several.
    #[test]
    fn every_name_rides_a_bounded_frame() {
        let long = "n".repeat(300);
        let entries: Vec<NotCarriedEntry> = (0..10_000)
            .map(|at| entry(&format!("{long}/{at:05}"), NotCarriedKind::Fifo))
            .collect();
        let directories = vec![KeptDirectory {
            relative_path: "kept".into(),
            raw_relative_path: None,
        }];
        let cut = frames(entries.clone(), directories.clone());
        assert!(cut.len() > 1, "ten thousand names cross a frame's bound");
        for frame in &cut {
            assert!(frame.encoded_len() <= MAX_NOT_CARRIED_FRAME_BYTES + 64);
        }
        let rejoined: Vec<NotCarriedEntry> =
            cut.iter().flat_map(|frame| frame.entries.clone()).collect();
        assert_eq!(rejoined, entries, "every name, in order");
        let kept: Vec<KeptDirectory> = cut
            .iter()
            .flat_map(|frame| frame.kept_directories.clone())
            .collect();
        assert_eq!(kept, directories);
        assert!(frames(Vec::new(), Vec::new()).is_empty());
        let huge = entry(
            &"x".repeat(MAX_NOT_CARRIED_FRAME_BYTES + 1),
            NotCarriedKind::Link,
        );
        let alone = frames(
            vec![entry("a", NotCarriedKind::Fifo), huge.clone()],
            Vec::new(),
        );
        assert_eq!(alone.len(), 2, "a name past the bound rides alone");
        assert_eq!(alone[1].entries, vec![huge]);
    }

    /// The destination counts every entry, names a bounded sample, keeps
    /// every name on a mirror — and refuses a frame that breaks the
    /// contract.
    #[test]
    fn the_destination_counts_names_and_keeps_every_name() {
        let mut kept = NotCarriedAtDestination::default();
        let frame = ManifestNotCarried {
            entries: (0..100)
                .map(|at| entry(&format!("p{at}"), NotCarriedKind::Fifo))
                .chain([NotCarriedEntry {
                    relative_path: "x\u{fffd}".into(),
                    raw_relative_path: Some(b"x\xff".to_vec()),
                    kind: NotCarriedKind::Link.to_wire() as i32,
                }])
                .collect(),
            kept_directories: vec![KeptDirectory {
                relative_path: "d".into(),
                raw_relative_path: None,
            }],
        };
        let mut told = 0;
        kept.take(frame, true, |_, _| told += 1).unwrap();
        assert_eq!(told, 101);
        assert_eq!(kept.counts.fifo, 100);
        assert_eq!(kept.counts.link, 1);
        let (named, truncated) = kept.named();
        assert_eq!(named.len(), MAX_NOT_CARRIED_NAMED);
        assert!(truncated);
        assert_eq!(kept.protected.len(), 100, "every name kept, none sampled");
        assert_eq!(kept.protected_raw.len(), 1);
        assert_eq!(kept.protected_raw[0].raw, b"x\xff".to_vec());
        assert_eq!(kept.kept_directories, vec!["d".to_string()]);

        let mut copy = NotCarriedAtDestination::default();
        copy.take(
            ManifestNotCarried {
                entries: vec![entry("p", NotCarriedKind::Socket)],
                kept_directories: Vec::new(),
            },
            false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(copy.counts.socket, 1);
        assert!(copy.protected.is_empty(), "nothing kept off a mirror");

        for (bad, mirror) in [
            (
                ManifestNotCarried {
                    entries: vec![NotCarriedEntry {
                        relative_path: "p".into(),
                        raw_relative_path: None,
                        kind: 0,
                    }],
                    kept_directories: Vec::new(),
                },
                true,
            ),
            (
                ManifestNotCarried {
                    entries: vec![entry("../out", NotCarriedKind::Fifo)],
                    kept_directories: Vec::new(),
                },
                true,
            ),
            (
                ManifestNotCarried {
                    entries: vec![entry("", NotCarriedKind::Fifo)],
                    kept_directories: Vec::new(),
                },
                true,
            ),
            (
                ManifestNotCarried {
                    entries: vec![NotCarriedEntry {
                        relative_path: "a".into(),
                        raw_relative_path: Some(b"../\xff".to_vec()),
                        kind: NotCarriedKind::Fifo.to_wire() as i32,
                    }],
                    kept_directories: Vec::new(),
                },
                true,
            ),
            (
                ManifestNotCarried {
                    entries: Vec::new(),
                    kept_directories: vec![KeptDirectory {
                        relative_path: "d".into(),
                        raw_relative_path: None,
                    }],
                },
                false,
            ),
        ] {
            let mut kept = NotCarriedAtDestination::default();
            assert!(
                kept.take(bad.clone(), mirror, |_, _| {}).is_err(),
                "{bad:?}"
            );
        }
    }
}
