//! LIST_JOBS "The saved selection" (rules 7, 9, 14): what a job made from a
//! list holds — its entries, in order, each its exact names and what it
//! was, and its number — and what the run that is given it says of an entry
//! it could not take.
//!
//! The selection is blit's, not the user's: no line, no comment, nothing to
//! read again. For people it keeps the list file's name, how many lines it
//! had and how many were skipped. The form is versioned
//! ([`SELECTION_FORMAT`], [`SELECTION_VERSION`]). The root entry — the
//! source itself — has no names, and is told from a selection that holds no
//! entry. A selection read from a job file is checked as it is read
//! ([`Selection::check`]): an entry whose names are not plain names, two
//! entries that are one, an entry inside a listed folder, are refused.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::resolve::{Entry, Name, Resolution, Was};

pub const SELECTION_FORMAT: &str = "blit-selection";
/// The version this build writes, and the newest it reads.
pub const SELECTION_VERSION: u32 = 1;

/// The entries a job's run is given as its manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub format: String,
    pub version: u32,
    /// The list file's name, as it was given — for people.
    pub list: String,
    /// How many lines the list had, and how many of them were skipped —
    /// for people.
    pub lines: u64,
    pub skipped: u64,
    pub entries: Vec<SavedEntry>,
}

/// One entry of a selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedEntry {
    /// Its number among the entries (1 is the first).
    pub number: u64,
    /// The line of the list it was resolved from — for people.
    pub line: u64,
    /// What it was when the list was resolved: what the run opens it as.
    pub was: SavedWas,
    /// Its path below the source, as the names the source stores: none for
    /// the source itself.
    pub names: Vec<SavedName>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SavedWas {
    File,
    Folder,
    Link,
}

/// A name as a job file holds it: text, or — a name that is not text — its
/// bytes in hexadecimal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedName {
    Text(String),
    Bytes {
        #[serde(rename = "bytes_hex")]
        hex: String,
    },
}

impl From<Was> for SavedWas {
    fn from(was: Was) -> Self {
        match was {
            Was::File => SavedWas::File,
            Was::Folder => SavedWas::Folder,
            Was::Link => SavedWas::Link,
        }
    }
}

impl From<SavedWas> for Was {
    fn from(was: SavedWas) -> Self {
        match was {
            SavedWas::File => Was::File,
            SavedWas::Folder => Was::Folder,
            SavedWas::Link => Was::Link,
        }
    }
}

impl From<&Name> for SavedName {
    fn from(name: &Name) -> Self {
        match name {
            Name::Text(text) => SavedName::Text(text.clone()),
            Name::Bytes(bytes) => SavedName::Bytes {
                hex: bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
            },
        }
    }
}

impl SavedName {
    /// The name, or `None` where its bytes are not hexadecimal.
    pub fn name(&self) -> Option<Name> {
        match self {
            SavedName::Text(text) => Some(Name::Text(text.clone())),
            SavedName::Bytes { hex } => {
                if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
                    return None;
                }
                let bytes = (0..hex.len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
                    .collect::<Option<Vec<u8>>>()?;
                // Bytes that are text are kept as the text they are.
                Some(Name::from_bytes(bytes))
            }
        }
    }
}

/// Why a selection read from a job file is refused — in words: it decides
/// only that the job is not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionRefused(pub String);

impl std::fmt::Display for SelectionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "its list's selection is refused: {}", self.0)
    }
}

impl std::error::Error for SelectionRefused {}

/// One entry, as a run takes it: its number, its names, what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEntry {
    pub number: u64,
    pub names: Vec<Name>,
    pub was: Was,
}

impl RunEntry {
    /// Its path below the source on this machine.
    pub fn relative(&self) -> PathBuf {
        self.names.iter().map(Name::to_path).collect()
    }

    /// For people: its path below the source, `.` for the source itself.
    pub fn shown(&self) -> String {
        super::resolve::shown_names(&self.names)
    }
}

impl Selection {
    /// The selection a list resolved to.
    pub fn of(resolution: &Resolution) -> Self {
        Self {
            format: SELECTION_FORMAT.into(),
            version: SELECTION_VERSION,
            list: resolution.report.list.clone(),
            lines: resolution.report.lines,
            skipped: resolution.report.skipped,
            entries: resolution
                .entries
                .iter()
                .map(|entry: &Entry| SavedEntry {
                    number: entry.number,
                    line: entry.line,
                    was: entry.was.into(),
                    names: entry.names.iter().map(SavedName::from).collect(),
                })
                .collect(),
        }
    }

    /// Checked as it is read from a job file: its form and version, and
    /// every entry's names plain names — none empty, `.` or `..`, none
    /// holding a separator or a NUL — no entry twice, none inside a listed
    /// folder, and none beside a source that is one entry and no folder (a
    /// file, or a link typed as itself, `tf-5e`). A job file is text anyone
    /// can edit; what reaches the engine is only what the resolver could
    /// have made.
    pub fn check(&self) -> Result<(), SelectionRefused> {
        if self.format != SELECTION_FORMAT {
            return Err(SelectionRefused(format!(
                "it is not a {SELECTION_FORMAT} (format {:?})",
                self.format
            )));
        }
        if self.version != SELECTION_VERSION {
            return Err(SelectionRefused(format!(
                "it is version {}; this blit reads {SELECTION_VERSION}",
                self.version
            )));
        }
        let entries = self.run_entries()?;
        let mut keys = std::collections::HashSet::new();
        let mut folders = std::collections::HashSet::new();
        for entry in &entries {
            if entry.names.is_empty() && entry.was != Was::Folder && entries.len() > 1 {
                return Err(SelectionRefused(format!(
                    "entry {} is the source itself as one {}, and other entries are listed \
                     beside it",
                    entry.number,
                    entry.was.word()
                )));
            }
            let key: Vec<Vec<u8>> = entry.names.iter().map(|n| n.bytes().to_vec()).collect();
            if entry.was == Was::Folder {
                folders.insert(key.clone());
            }
            if !keys.insert(key) {
                return Err(SelectionRefused(format!(
                    "entry {} ({}) is listed twice",
                    entry.number,
                    entry.shown()
                )));
            }
        }
        for entry in &entries {
            let key: Vec<Vec<u8>> = entry.names.iter().map(|n| n.bytes().to_vec()).collect();
            if (0..key.len()).any(|depth| folders.contains(&key[..depth])) {
                return Err(SelectionRefused(format!(
                    "entry {} ({}) lies inside a listed folder",
                    entry.number,
                    entry.shown()
                )));
            }
        }
        Ok(())
    }

    /// The entries as a run takes them; refused where a name is no plain
    /// name.
    pub fn run_entries(&self) -> Result<Vec<RunEntry>, SelectionRefused> {
        self.entries
            .iter()
            .map(|entry| {
                let names = entry
                    .names
                    .iter()
                    .map(|saved| {
                        saved.name().filter(plain).ok_or_else(|| {
                            SelectionRefused(format!(
                                "entry {} holds a name that is no plain name: {saved:?}",
                                entry.number
                            ))
                        })
                    })
                    .collect::<Result<Vec<Name>, _>>()?;
                Ok(RunEntry {
                    number: entry.number,
                    names,
                    was: entry.was.into(),
                })
            })
            .collect()
    }
}

/// A plain name: one name of a path — not empty, not `.` or `..`, holding
/// no separator of this system and no NUL.
fn plain(name: &Name) -> bool {
    let bytes = name.bytes();
    !bytes.is_empty()
        && bytes != b"."
        && bytes != b".."
        && !bytes.contains(&b'/')
        && !bytes.contains(&0)
        && !(cfg!(windows) && bytes.contains(&b'\\'))
}

/// Why a run did not take an entry as what it was when the list was
/// resolved — a kind, never words to be read back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunSkip {
    /// Nothing stands there now.
    Gone,
    /// Something else stands there now.
    NowA(NowIs),
    /// A link stands on its way now (or, of a file or a folder, at it): it
    /// is not read through.
    ThroughALink,
    /// It lies inside the destination: a job never reads what it writes.
    InsideTheDestination,
    /// What stands there could not be looked at.
    NotLookedAt(std::io::ErrorKind),
}

/// What stands where an entry was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NowIs {
    File,
    Folder,
    Link,
    Other,
}

impl RunSkip {
    /// The kind, in `--json`.
    pub fn word(self) -> &'static str {
        match self {
            RunSkip::Gone => "gone",
            RunSkip::NowA(_) => "no_longer_what_it_was",
            RunSkip::ThroughALink => "through_a_link",
            RunSkip::InsideTheDestination => "inside_the_destination",
            RunSkip::NotLookedAt(_) => "not_looked_at",
        }
    }

    /// In words, for people.
    pub fn said(self) -> String {
        match self {
            RunSkip::Gone => "it is gone since the list was resolved".into(),
            RunSkip::NowA(now) => format!(
                "a {} stands there now",
                match now {
                    NowIs::File => "file",
                    NowIs::Folder => "folder",
                    NowIs::Link => "symbolic link",
                    NowIs::Other => "thing that is no file, folder or link",
                }
            ),
            RunSkip::ThroughALink => {
                "a symbolic link stands on its way now, and nothing is read through a link".into()
            }
            RunSkip::InsideTheDestination => {
                "it lies inside the destination, and a job never reads what it writes".into()
            }
            RunSkip::NotLookedAt(kind) => format!("it could not be looked at ({kind})"),
        }
    }
}

/// An entry a run skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrySkipped {
    pub number: u64,
    pub names: Vec<Name>,
    pub was: Was,
    pub why: RunSkip,
}

impl EntrySkipped {
    /// In words, for people.
    pub fn said(&self) -> String {
        format!(
            "entry {} `{}` (a {} when the list was resolved): {}",
            self.number,
            super::resolve::shown_names(&self.names),
            self.was.word(),
            self.why.said()
        )
    }
}

/// The entries a run skipped: each counted, the first
/// [`super::resolve::KEPT`] kept.
#[derive(Debug, Default)]
pub struct SelectionSkips(std::sync::Mutex<(u64, Vec<EntrySkipped>)>);

impl SelectionSkips {
    pub fn skip(&self, skipped: EntrySkipped) {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.0 += 1;
        if held.1.len() < super::resolve::KEPT {
            held.1.push(skipped);
        }
    }

    /// How many, and those kept.
    pub fn take(&self) -> (u64, Vec<EntrySkipped>) {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(number: u64, was: SavedWas, names: &[SavedName]) -> SavedEntry {
        SavedEntry {
            number,
            line: number,
            was,
            names: names.to_vec(),
        }
    }

    fn selection(entries: Vec<SavedEntry>) -> Selection {
        Selection {
            format: SELECTION_FORMAT.into(),
            version: SELECTION_VERSION,
            list: "list.txt".into(),
            lines: 3,
            skipped: 0,
            entries,
        }
    }

    fn text(name: &str) -> SavedName {
        SavedName::Text(name.into())
    }

    #[test]
    fn a_selection_is_written_and_read_back_exactly() {
        let saved = selection(vec![
            entry(1, SavedWas::Folder, &[text("photos")]),
            entry(
                2,
                SavedWas::File,
                &[text("a"), SavedName::from(&Name::Bytes(b"b\xff".to_vec()))],
            ),
            entry(3, SavedWas::Link, &[text("to")]),
        ]);
        let json = serde_json::to_string(&saved).unwrap();
        assert!(json.contains(r#"{"bytes_hex":"62ff"}"#), "{json}");
        let read: Selection = serde_json::from_str(&json).unwrap();
        assert_eq!(read, saved);
        read.check().expect("plain");
        let entries = read.run_entries().unwrap();
        assert_eq!(entries[1].names[1], Name::Bytes(b"b\xff".to_vec()));
        // The root: no names, and told from no entry at all.
        let root = selection(vec![entry(1, SavedWas::Folder, &[])]);
        root.check().expect("the root");
        assert_eq!(root.run_entries().unwrap()[0].names, Vec::<Name>::new());
        selection(vec![]).check().expect("no entry");
    }

    #[test]
    fn a_selection_read_from_a_job_file_holds_only_what_a_resolver_makes() {
        let refused = |entries: Vec<SavedEntry>| selection(entries).check().is_err();
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(
                refused(vec![entry(1, SavedWas::File, &[text(bad)])]),
                "{bad:?}"
            );
        }
        assert!(refused(vec![entry(
            1,
            SavedWas::File,
            &[SavedName::Bytes { hex: "2f".into() }]
        )]));
        assert!(refused(vec![entry(
            1,
            SavedWas::File,
            &[SavedName::Bytes { hex: "zz".into() }]
        )]));
        assert!(refused(vec![
            entry(1, SavedWas::File, &[text("a")]),
            entry(2, SavedWas::File, &[text("a")]),
        ]));
        assert!(refused(vec![
            entry(1, SavedWas::Folder, &[text("p")]),
            entry(2, SavedWas::File, &[text("p"), text("x")]),
        ]));
        // TREE_FIDELITY D3 (`tf-5e`): the source itself may be one link, as
        // it may be one file — alone: nothing lies beside such a source.
        assert!(!refused(vec![entry(1, SavedWas::Link, &[])]));
        assert!(!refused(vec![entry(1, SavedWas::File, &[])]));
        for one in [SavedWas::Link, SavedWas::File] {
            assert!(refused(vec![
                entry(1, one, &[]),
                entry(2, SavedWas::File, &[text("x")]),
            ]));
        }
        let mut other = selection(vec![]);
        other.version = 2;
        assert!(other.check().is_err());
    }
}
