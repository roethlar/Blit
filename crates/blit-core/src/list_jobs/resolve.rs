//! LIST_JOBS "Resolving" (rules 1, 3, 4, 5, 13): a list's lines looked up on
//! this machine, beneath the source's root, and made into exact entries —
//! with every line accounted for. Nothing at the source or the destination
//! is changed: resolving only looks.
//!
//! Each line is read by this machine's path syntax ([`super::syntax`]) and
//! looked up relative to the source, or — a full path — below the source's
//! own path. What it finds decides the entry: a file; a folder (the folder
//! and everything in it, as it stands when the job runs); a symbolic link,
//! where links are carried (Linux, macOS), taken as the link itself. Every
//! other line is skipped, with its number and a reason that is a KIND
//! ([`SkipReason`]; D-2026-11-24-1).
//!
//! Every look beneath the root is by descriptor on Unix — a name at a time
//! from the root the resolver holds, never through a link (`rooted`,
//! `held`: TREE_FIDELITY slice 2). The root itself is the operand as typed:
//! a link AT it is followed, once, as a transfer follows it. Off Unix a name
//! is looked at by its path, as a transfer's source is read there.
//!
//! An entry is saved under the name the source's own directory stores for
//! it: the line's name where the directory lists it so, and otherwise the
//! one name the directory lists for the entry the disk found (a disk that
//! folds case found `Report` for `REPORT`). That needs the listing of each
//! directory that holds a listed entry — read as far as the name, once, and
//! kept, within [`NAMES_HELD`] names in all. Nothing else is listed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use super::syntax::{self, Root, Step, Syntax, Written};
use super::text::{self, Line, ListRefusal};
use crate::not_carried::NotCarriedKind;

/// How many of each list a report keeps by line — the skipped lines, the
/// duplicates, the lines a listed folder covers. Each is counted exactly;
/// past this many, the rest are counted and not kept, and the report says
/// so ([`Report::skipped_cut`]).
pub const KEPT: usize = 1000;

/// At most this many names of the listings read are kept at once; past it
/// they are let go and read again where needed.
pub const NAMES_HELD: usize = 1 << 20;

/// One name of an entry's path below the source, exactly as the source's
/// directory stores it: text, or — where it is not text — its own bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Name {
    Text(String),
    Bytes(Vec<u8>),
}

impl Name {
    /// The name whose bytes these are: text where they are UTF-8.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Name::Text(text),
            Err(not_text) => Name::Bytes(not_text.into_bytes()),
        }
    }

    /// Its bytes (on Windows, as this machine's own names are held as
    /// bytes: WTF-8).
    pub fn bytes(&self) -> &[u8] {
        match self {
            Name::Text(text) => text.as_bytes(),
            Name::Bytes(bytes) => bytes,
        }
    }

    /// The name as a path's one component on this machine.
    pub fn to_path(&self) -> PathBuf {
        match self {
            Name::Text(text) => PathBuf::from(text),
            Name::Bytes(bytes) => crate::raw_name::path_from_raw(bytes),
        }
    }
}

/// What an entry was when it was resolved — what the run opens it as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Was {
    File,
    /// The folder and everything in it, as it stands when the job runs.
    Folder,
    /// A symbolic link, taken as the link itself.
    Link,
}

impl Was {
    /// The word for it, in a job file and in `--json`.
    pub fn word(self) -> &'static str {
        match self {
            Was::File => "file",
            Was::Folder => "folder",
            Was::Link => "link",
        }
    }
}

/// One entry a list resolved to: its path below the source as the names
/// the source stores — none for the source itself, the root — what it was,
/// its number among the entries (1 is the first) and the line it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub number: u64,
    pub line: u64,
    pub names: Vec<Name>,
    pub was: Was,
}

impl Entry {
    /// The source itself.
    pub fn is_root(&self) -> bool {
        self.names.is_empty()
    }

    /// Its path below the source, `/` between names, for people: every name
    /// shown as names are ([`crate::shown`]); `.` for the root.
    pub fn shown(&self) -> String {
        shown_names(&self.names)
    }

    /// Its path below the source on this machine.
    pub fn relative(&self) -> PathBuf {
        self.names.iter().map(Name::to_path).collect()
    }
}

/// `names` as people are shown a path below the source.
pub fn shown_names(names: &[Name]) -> String {
    if names.is_empty() {
        return ".".to_string();
    }
    names
        .iter()
        .map(|name| crate::shown::name_bytes(name.bytes()))
        .collect::<Vec<_>>()
        .join("/")
}

/// Why a line was skipped — a kind, never words to be read back
/// (D-2026-11-24-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Nothing stands there (or a file stands where the path goes on).
    NamesNothing,
    /// A full path outside the source, or a Windows path that names no
    /// place by itself (a drive's current folder, the current drive's
    /// root).
    OutsideTheSource,
    /// `..` climbs above the source.
    ClimbsAbove,
    /// It lies inside the destination: a job never reads what it writes.
    InsideTheDestination,
    /// It names what no transfer carries: a FIFO, a socket, a device — and
    /// on a system that carries no link (Windows), a link.
    NotCarried(NotCarriedKind),
    /// It cannot be told to be one directory entry: the disk found an entry
    /// whose directory lists it under none of the line's spelling, or under
    /// several names (one file hard-linked under each).
    NotOneEntry,
    /// The path goes through a symbolic link on its way, and nothing is read
    /// through a link.
    ThroughALink,
    /// What stands there could not be looked at (the system's error kind).
    NotLookedAt(io::ErrorKind),
}

impl SkipReason {
    /// The reason's kind, in `--json`.
    pub fn word(self) -> &'static str {
        match self {
            SkipReason::NamesNothing => "names_nothing",
            SkipReason::OutsideTheSource => "outside_the_source",
            SkipReason::ClimbsAbove => "climbs_above_the_source",
            SkipReason::InsideTheDestination => "inside_the_destination",
            SkipReason::NotCarried(_) => "not_carried",
            SkipReason::NotOneEntry => "not_one_entry",
            SkipReason::ThroughALink => "through_a_link",
            SkipReason::NotLookedAt(_) => "not_looked_at",
        }
    }

    /// The reason in words, for people — with what to do where there is
    /// something to do.
    pub fn said(self) -> String {
        match self {
            SkipReason::NamesNothing => "it names nothing in the source".into(),
            SkipReason::OutsideTheSource => {
                "it lies outside the source (write a path relative to the source, or a full path \
                 inside it)"
                    .into()
            }
            SkipReason::ClimbsAbove => "it climbs above the source with `..`".into(),
            SkipReason::InsideTheDestination => {
                "it lies inside the destination, and a job never reads what it writes".into()
            }
            SkipReason::NotCarried(kind) => format!(
                "it is {}, which no transfer carries",
                match kind {
                    NotCarriedKind::Link =>
                        "a symbolic link (links are not carried on this system)",
                    NotCarriedKind::Fifo => "a FIFO",
                    NotCarriedKind::Socket => "a socket",
                    NotCarriedKind::CharDevice | NotCarriedKind::BlockDevice => "a device",
                    NotCarriedKind::Other => "neither a file, a folder nor a link",
                }
            ),
            SkipReason::NotOneEntry => {
                "it cannot be told to be one directory entry (its folder lists it under none of \
                 this spelling, or under several names; write the name as the folder lists it)"
                    .into()
            }
            SkipReason::ThroughALink => {
                "its path goes through a symbolic link, and nothing is read through a link (list \
                 the path the link leads to, inside the source)"
                    .into()
            }
            SkipReason::NotLookedAt(kind) => {
                format!("what stands there could not be looked at ({kind})")
            }
        }
    }
}

/// A line skipped: its number, its text and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub line: u64,
    pub text: String,
    pub reason: SkipReason,
}

/// What the list became, for people and for `--json` (LIST_JOBS rule 11):
/// every line accounted for — an entry, part of a listed folder, a
/// duplicate, a comment, an empty line, or skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The list's file name, as given.
    pub list: String,
    pub lines: u64,
    pub comments: u64,
    pub empty: u64,
    /// Lines that are an entry already made by an earlier line.
    pub duplicates: u64,
    /// Lines whose entry lies inside a listed folder: that folder's
    /// content, not entries of their own.
    pub covered: u64,
    pub skipped: u64,
    /// The first [`KEPT`] skipped lines, in order.
    pub skipped_lines: Vec<Skipped>,
    /// The first [`KEPT`] duplicate lines and covered lines, by number.
    pub duplicate_lines: Vec<u64>,
    pub covered_lines: Vec<u64>,
    /// The source is ONE entry that is no folder — a file, or (TREE_FIDELITY
    /// D3, `tf-5e`) a link typed as itself: only the line naming it is an
    /// entry. `None` for a source that is a folder.
    pub source_is_one: Option<Was>,
}

impl Report {
    /// How many skipped lines are counted and not kept.
    pub fn skipped_cut(&self) -> u64 {
        self.skipped - self.skipped_lines.len() as u64
    }
}

/// A list resolved: its entries, in order, and what it became.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub entries: Vec<Entry>,
    pub report: Report,
}

/// What to resolve.
pub struct ResolveRequest<'a> {
    /// The list's bytes, as read.
    pub list: &'a [u8],
    /// The list's file name, for people.
    pub list_name: &'a str,
    /// The source, as typed.
    pub source: &'a Path,
    /// Where the destination lies below the source, when it lies there
    /// ([`crate::transfers::resolution::validate_local_transfer_roots`]).
    pub destination_within: Option<&'a Path>,
}

/// Why nothing was resolved.
#[derive(Debug)]
pub enum ResolveError {
    /// The list is refused whole.
    List(ListRefusal),
    /// The source could not be looked at.
    Source(io::Error),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::List(refusal) => refusal.fmt(f),
            ResolveError::Source(error) => write!(f, "the source could not be read: {error}"),
        }
    }
}

impl std::error::Error for ResolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ResolveError::List(refusal) => Some(refusal),
            ResolveError::Source(error) => Some(error),
        }
    }
}

/// Resolve `request`'s list on this machine (blocking: it reads the disk).
pub fn resolve(request: &ResolveRequest<'_>) -> Result<Resolution, ResolveError> {
    let text = text::decode(request.list).map_err(ResolveError::List)?;
    let syntax = Syntax::here();
    let destination: Option<Vec<Vec<u8>>> = request.destination_within.map(|within| {
        within
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name.as_encoded_bytes().to_vec()),
                _ => None,
            })
            .collect()
    });
    let disk = match Source::of(request.source).map_err(ResolveError::Source)? {
        Source::One(was) => {
            let roots = RootForms::of(request.source, was);
            let name = request
                .source
                .file_name()
                .map(|name| name.as_encoded_bytes().to_vec());
            let mut lookup = OneFile { name, syntax, was };
            return Ok(account(&text, request.list_name, Some(was), |line| {
                lookup.find(line, &roots)
            }));
        }
        Source::Folder(disk) => *disk,
    };
    let roots = RootForms::of(request.source, Was::Folder);
    let mut lookup = Lookup {
        disk,
        syntax,
        destination,
        canonical: Canonical::default(),
        links_carried: cfg!(unix),
    };
    Ok(account(&text, request.list_name, None, |line| {
        lookup.find(line, &roots)
    }))
}

/// What the source is, as the transfer that runs the job holds it.
enum Source {
    /// One entry that is no folder: a file, or a link typed as itself.
    One(Was),
    /// A folder, held to be looked in.
    Folder(Box<Disk>),
}

impl Source {
    /// TREE_FIDELITY D3 (`tf-5e`): the source held AS TYPED, as the transfer
    /// holds it (`SourceRoot::hold_as_typed`) — `link`, nothing after its
    /// name, is the link itself, one entry, never followed; `link/` is what
    /// it points to. A folder is held to be looked in; anything else is
    /// looked at in the directory that holds its name, itself.
    #[cfg(unix)]
    fn of(source: &Path) -> io::Result<Self> {
        use crate::rooted::{RootLink, SourceRoot};
        let root = SourceRoot::hold_as_typed(source, RootLink::as_typed(source));
        let not_held = match root.held_directory() {
            Ok(_) => return Ok(Self::Folder(Box::new(HeldDisk::of(root)))),
            Err(not_held) => not_held,
        };
        // Typed as a folder (`x/`, `.`) and none there: its own error.
        let found = root.look_at_itself().ok_or(not_held)??;
        match looked_of_stat(&found).kind {
            Found::File => Ok(Self::One(Was::File)),
            Found::Link => Ok(Self::One(Was::Link)),
            Found::Directory => Err(io::Error::other(
                "a folder came to stand at the source's name as it was looked at",
            )),
            Found::Other(_) => Err(io::Error::other(
                "the source is neither a file nor a folder",
            )),
        }
    }

    /// Off Unix the operand is followed, as a transfer's source there is.
    #[cfg(not(unix))]
    fn of(source: &Path) -> io::Result<Self> {
        let found = std::fs::metadata(source)?;
        if found.is_file() {
            return Ok(Self::One(Was::File));
        }
        if !found.is_dir() {
            return Err(io::Error::other(
                "the source is neither a file nor a folder",
            ));
        }
        Ok(Self::Folder(Box::new(PathDisk::hold(source)?)))
    }
}

/// Every line of `text` accounted for, each path line looked up by `find`.
fn account(
    text: &str,
    list_name: &str,
    source_is_one: Option<Was>,
    mut find: impl FnMut(&str) -> Result<(Vec<Name>, Was), SkipReason>,
) -> Resolution {
    struct Made {
        line: u64,
        names: Vec<Name>,
        key: Vec<Vec<u8>>,
        was: Was,
    }
    let mut report = Report {
        list: list_name.to_string(),
        source_is_one,
        ..Report::default()
    };
    let mut made: Vec<Made> = Vec::new();
    let mut by_key: HashMap<Vec<Vec<u8>>, usize> = HashMap::new();
    for (number, line) in text::lines(text) {
        report.lines = number;
        let path = match line {
            Line::Empty => {
                report.empty += 1;
                continue;
            }
            Line::Comment => {
                report.comments += 1;
                continue;
            }
            Line::Path(path) => path,
        };
        match find(path) {
            Ok((names, was)) => {
                let key: Vec<Vec<u8>> = names.iter().map(|name| name.bytes().to_vec()).collect();
                if by_key.contains_key(&key) {
                    report.duplicates += 1;
                    if report.duplicate_lines.len() < KEPT {
                        report.duplicate_lines.push(number);
                    }
                    continue;
                }
                by_key.insert(key.clone(), made.len());
                made.push(Made {
                    line: number,
                    names,
                    key,
                    was,
                });
            }
            Err(reason) => {
                report.skipped += 1;
                if report.skipped_lines.len() < KEPT {
                    report.skipped_lines.push(Skipped {
                        line: number,
                        text: path.to_string(),
                        reason,
                    });
                }
            }
        }
    }
    // A line inside a listed folder is that folder's content (the owner:
    // it "gets swept up"), whichever came first in the list.
    let folders: HashSet<Vec<Vec<u8>>> = made
        .iter()
        .filter(|made| made.was == Was::Folder)
        .map(|made| made.key.clone())
        .collect();
    drop(by_key);
    let mut entries = Vec::with_capacity(made.len());
    let mut covered_lines = Vec::new();
    for made in made {
        let covered = (0..made.key.len()).any(|depth| folders.contains(&made.key[..depth]));
        if covered {
            report.covered += 1;
            covered_lines.push(made.line);
            continue;
        }
        entries.push(Entry {
            number: entries.len() as u64 + 1,
            line: made.line,
            names: made.names,
            was: made.was,
        });
    }
    covered_lines.sort_unstable();
    covered_lines.truncate(KEPT);
    report.covered_lines = covered_lines;
    Resolution { entries, report }
}

/// The source's own path as a full path, in each form a line may give it:
/// made absolute from the folder the command runs in, and as the disk
/// resolves it.
struct RootForms {
    absolute: Option<String>,
    canonical: Option<PathBuf>,
    canonical_text: Option<String>,
}

impl RootForms {
    /// The forms of `source`, which is `was`: a link typed as itself
    /// resolved as the place it stands — the directory that holds its name,
    /// as the disk resolves it, and its name there — never through it.
    fn of(source: &Path, was: Was) -> Self {
        let absolute = std::path::absolute(source)
            .ok()
            .and_then(|path| path.to_str().map(str::to_string));
        let canonical = match (was, source.file_name()) {
            (Was::Link, Some(name)) => {
                let parent = match source.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    _ => Path::new("."),
                };
                std::fs::canonicalize(parent)
                    .ok()
                    .map(|parent| parent.join(name))
            }
            (Was::Link, None) => None,
            _ => std::fs::canonicalize(source).ok(),
        };
        let canonical_text = canonical
            .as_ref()
            .and_then(|path| path.to_str().map(str::to_string));
        Self {
            absolute,
            canonical,
            canonical_text,
        }
    }

    /// Where `steps` (after `root`) go below the source, by the text of the
    /// source's own path in either form.
    fn below_by_text(&self, root: &Root, steps: &[Step<'_>], syntax: Syntax) -> Option<usize> {
        [self.absolute.as_deref(), self.canonical_text.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|text| syntax::full_path(text, syntax))
            .find_map(|(source_root, names)| {
                syntax::below(root, steps, &source_root, &names, syntax)
            })
    }
}

/// A full path's leading parts as the disk resolves them (`canonicalize`
/// — the parts ABOVE the source, never beneath it), remembered.
#[derive(Default)]
struct Canonical {
    resolved: HashMap<PathBuf, Option<PathBuf>>,
}

impl Canonical {
    const KEPT: usize = 4096;

    fn of(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(known) = self.resolved.get(path) {
            return known.clone();
        }
        if self.resolved.len() >= Self::KEPT {
            self.resolved.clear();
        }
        let resolved = std::fs::canonicalize(path).ok();
        self.resolved.insert(path.to_path_buf(), resolved.clone());
        resolved
    }

    /// Where `steps` go below the source `canonical_root` when one of the
    /// line's leading parts IS the source as the disk resolves it — the
    /// shortest such part: the line reaches the source by another spelling
    /// of its path (a link above it, `..`). A leading part that resolves to
    /// a place strictly inside the source reaches it through a link outside
    /// it: outside, as is a line no part of which resolves there.
    fn below(&mut self, root: &Root, steps: &[Step<'_>], canonical_root: &Path) -> Option<usize> {
        let mut path = root_path(root)?;
        for taken in 0..=steps.len() {
            if taken > 0 {
                match steps[taken - 1] {
                    Step::Name(name) => path.push(name),
                    Step::Up => path.push(".."),
                }
            }
            let resolved = self.of(&path)?;
            if resolved == canonical_root {
                return Some(taken);
            }
            if resolved.starts_with(canonical_root) {
                return None;
            }
        }
        None
    }
}

/// A [`Root`] as a path of this machine.
fn root_path(root: &Root) -> Option<PathBuf> {
    match root {
        Root::Unix => cfg!(unix).then(|| PathBuf::from("/")),
        Root::Drive(letter) => cfg!(windows).then(|| PathBuf::from(format!("{letter}:\\"))),
        Root::Unc { server, share } => {
            cfg!(windows).then(|| PathBuf::from(format!(r"\\{server}\{share}\")))
        }
    }
}

/// The lines of a source that is ONE entry and no folder — a file, or a link
/// typed as itself (`tf-5e`): the line naming it — `.`, its own name, its
/// full path — is the root entry; any other line is skipped.
struct OneFile {
    name: Option<Vec<u8>>,
    syntax: Syntax,
    was: Was,
}

impl OneFile {
    fn find(&mut self, line: &str, roots: &RootForms) -> Result<(Vec<Name>, Was), SkipReason> {
        let was = self.was;
        let root = || Ok((Vec::new(), was));
        match syntax::read(line, self.syntax) {
            Written::NoPlace => Err(SkipReason::OutsideTheSource),
            Written::Relative { steps, .. } => {
                if steps.contains(&Step::Up) {
                    return Err(SkipReason::ClimbsAbove);
                }
                match steps.as_slice() {
                    [] => root(),
                    [Step::Name(name)]
                        if self.name.as_deref().is_some_and(|own| {
                            std::str::from_utf8(own)
                                .is_ok_and(|own| self.syntax.same_name(own, name))
                        }) =>
                    {
                        root()
                    }
                    _ => Err(SkipReason::NamesNothing),
                }
            }
            Written::Full {
                root: at, steps, ..
            } => {
                let below = roots.below_by_text(&at, &steps, self.syntax).or_else(|| {
                    let canonical = roots.canonical.as_deref()?;
                    if was != Was::Link {
                        return Canonical::default().below(&at, &steps, canonical);
                    }
                    // A link typed as itself: the line's leading parts as the
                    // disk resolves them, and its last name, never followed.
                    let (Step::Name(last), way) = steps.split_last()? else {
                        return None;
                    };
                    let mut parent = root_path(&at)?;
                    for step in way {
                        match step {
                            Step::Name(name) => parent.push(name),
                            Step::Up => parent.push(".."),
                        }
                    }
                    let own = std::str::from_utf8(self.name.as_deref()?).ok()?;
                    (std::fs::canonicalize(&parent).ok()?.as_path() == canonical.parent()?
                        && self.syntax.same_name(own, last))
                    .then_some(steps.len())
                });
                match below {
                    Some(taken) if taken == steps.len() => root(),
                    Some(_) => Err(SkipReason::NamesNothing),
                    None => Err(SkipReason::OutsideTheSource),
                }
            }
        }
    }
}

/// The lines of a source that is a folder, looked up beneath it.
struct Lookup {
    disk: Disk,
    syntax: Syntax,
    /// Where the destination lies below the source, by its names.
    destination: Option<Vec<Vec<u8>>>,
    canonical: Canonical,
    /// Links are carried from this system (Unix).
    links_carried: bool,
}

impl Lookup {
    fn find(&mut self, line: &str, roots: &RootForms) -> Result<(Vec<Name>, Was), SkipReason> {
        let (steps, directory) = match syntax::read(line, self.syntax) {
            Written::NoPlace => return Err(SkipReason::OutsideTheSource),
            Written::Relative { steps, directory } => (steps, directory),
            Written::Full {
                root,
                steps,
                directory,
            } => {
                let below = roots.below_by_text(&root, &steps, self.syntax).or_else(|| {
                    self.canonical
                        .below(&root, &steps, roots.canonical.as_deref()?)
                });
                match below {
                    Some(taken) => (steps[taken..].to_vec(), directory),
                    None => return Err(SkipReason::OutsideTheSource),
                }
            }
        };
        let (names, kind) = self.walk(&steps)?;
        let was = match kind {
            Found::Directory => Was::Folder,
            // A path written as a directory's (`a.txt/`) the OS reads only
            // as one.
            Found::File if directory => return Err(SkipReason::NamesNothing),
            Found::File => Was::File,
            Found::Link if directory => return Err(SkipReason::ThroughALink),
            Found::Link if self.links_carried => Was::Link,
            Found::Link => return Err(SkipReason::NotCarried(NotCarriedKind::Link)),
            Found::Other(kind) => return Err(SkipReason::NotCarried(kind)),
        };
        if let Some(destination) = &self.destination {
            if lies_within(&names, destination) {
                return Err(SkipReason::InsideTheDestination);
            }
        }
        Ok((names.into_iter().map(Name::from_bytes).collect(), was))
    }

    /// `steps` looked up beneath the root, a name at a time: each name on
    /// the way a directory (never a link), each `..` one level back up —
    /// never above the root. The names as the source stores them, and what
    /// the last is.
    fn walk(&mut self, steps: &[Step<'_>]) -> Result<(Vec<Vec<u8>>, Found), SkipReason> {
        let mut names: Vec<Vec<u8>> = Vec::new();
        let mut last = Found::Directory;
        for (index, step) in steps.iter().enumerate() {
            let typed = match step {
                Step::Up => {
                    if names.pop().is_none() {
                        return Err(SkipReason::ClimbsAbove);
                    }
                    last = Found::Directory;
                    continue;
                }
                Step::Name(name) => name.as_bytes(),
            };
            let looked = self.disk.look(&names, typed).map_err(LookFailed::reason)?;
            let stored = self.stored(&names, typed, &looked)?;
            let on_the_way = index + 1 < steps.len();
            match looked.kind {
                Found::Directory => {}
                _ if !on_the_way => {}
                Found::Link => return Err(SkipReason::ThroughALink),
                Found::File | Found::Other(_) => return Err(SkipReason::NamesNothing),
            }
            names.push(stored);
            last = looked.kind;
        }
        Ok((names, last))
    }

    /// The name the directory `parent` stores for the entry `looked` that
    /// the name `typed` found: `typed` itself where the directory lists it
    /// so; otherwise the ONE name it lists for that entry.
    fn stored(
        &mut self,
        parent: &[Vec<u8>],
        typed: &[u8],
        looked: &Looked,
    ) -> Result<Vec<u8>, SkipReason> {
        let unread = |error: io::Error| SkipReason::NotLookedAt(error.kind());
        if self.disk.lists(parent, typed).map_err(unread)? {
            return Ok(typed.to_vec());
        }
        let Some(identity) = looked.identity else {
            return Err(SkipReason::NotOneEntry);
        };
        // A directory has one name; anything else may have several.
        let several = looked.kind != Found::Directory && looked.names > 1;
        let mut pairs = Vec::new();
        for name in self.disk.names(parent).map_err(unread)? {
            let same = self
                .disk
                .look(parent, &name)
                .is_ok_and(|other| other.identity == Some(identity));
            if same {
                pairs.push(name);
                if !several {
                    break;
                }
            }
        }
        match <[Vec<u8>; 1]>::try_from(pairs) {
            Ok([one]) => Ok(one),
            Err(_) => Err(SkipReason::NotOneEntry),
        }
    }
}

/// Whether the names `names` lie at or below `within`'s — compared as the
/// walk compares the destination it leaves out (by case where the system
/// folds it: Windows, macOS).
fn lies_within(names: &[Vec<u8>], within: &[Vec<u8>]) -> bool {
    names.len() >= within.len()
        && names.iter().zip(within).all(|(name, other)| {
            name == other
                || (cfg!(any(windows, target_os = "macos"))
                    && String::from_utf8_lossy(name).to_lowercase()
                        == String::from_utf8_lossy(other).to_lowercase())
        })
}

/// What a look found at a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    File,
    Directory,
    Link,
    Other(NotCarriedKind),
}

/// A look at one name, itself — a link being a link.
#[derive(Debug, Clone, Copy)]
struct Looked {
    kind: Found,
    /// Which entry it is, where the system says.
    identity: Option<(u64, u64)>,
    /// How many names it has.
    names: u64,
}

/// Why a look found nothing to go on.
#[derive(Debug)]
enum LookFailed {
    Missing,
    /// A link on the way (by descriptor, Unix; nothing is held elsewhere).
    #[cfg_attr(not(unix), allow(dead_code))]
    ThroughALink,
    Other(io::Error),
}

impl LookFailed {
    fn of(error: io::Error) -> Self {
        #[cfg(unix)]
        if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
            return LookFailed::Missing;
        }
        if error.kind() == io::ErrorKind::NotFound {
            return LookFailed::Missing;
        }
        LookFailed::Other(error)
    }

    fn reason(self) -> SkipReason {
        match self {
            LookFailed::Missing => SkipReason::NamesNothing,
            LookFailed::ThroughALink => SkipReason::ThroughALink,
            LookFailed::Other(error) => SkipReason::NotLookedAt(error.kind()),
        }
    }
}

fn found_of_kind(kind: crate::listing::Kind) -> Found {
    use crate::listing::Kind;
    match kind {
        Kind::File => Found::File,
        Kind::Directory => Found::Directory,
        Kind::Link => Found::Link,
        other => Found::Other(NotCarriedKind::of_listed(other).unwrap_or(NotCarriedKind::Other)),
    }
}

/// The directories' listings read so far, each read as far as it had to be
/// (a name found stops it) and kept — within [`NAMES_HELD`] names, and with
/// at most [`Listings::OPEN`] still open to be read on.
struct Listings<S> {
    dirs: HashMap<Vec<Vec<u8>>, Listing<S>>,
    held: usize,
    open: VecDeque<Vec<Vec<u8>>>,
}

struct Listing<S> {
    names: HashSet<Vec<u8>>,
    complete: bool,
    stream: Option<S>,
}

impl<S> Default for Listings<S> {
    fn default() -> Self {
        Self {
            dirs: HashMap::new(),
            held: 0,
            open: VecDeque::new(),
        }
    }
}

impl<S: Iterator<Item = io::Result<Vec<u8>>>> Listings<S> {
    const OPEN: usize = 8;

    /// Read `dir`'s listing on (opened by `open`) until `until` says stop
    /// or it ends.
    fn read_on(
        &mut self,
        dir: &[Vec<u8>],
        open: impl FnOnce() -> io::Result<S>,
        mut until: impl FnMut(&HashSet<Vec<u8>>) -> bool,
    ) -> io::Result<&HashSet<Vec<u8>>> {
        if self.held > NAMES_HELD {
            self.dirs.clear();
            self.open.clear();
            self.held = 0;
        }
        if !self.dirs.contains_key(dir) {
            self.dirs.insert(
                dir.to_vec(),
                Listing {
                    names: HashSet::new(),
                    complete: false,
                    stream: None,
                },
            );
        }
        let done = {
            let listing = self.dirs.get(dir).expect("inserted above");
            listing.complete || until(&listing.names)
        };
        if !done {
            if self
                .dirs
                .get(dir)
                .is_some_and(|listing| listing.stream.is_none())
            {
                let stream = open()?;
                if self.open.len() >= Self::OPEN {
                    if let Some(oldest) = self.open.pop_front() {
                        if let Some(listing) = self.dirs.get_mut(&oldest) {
                            listing.stream = None;
                        }
                    }
                }
                self.open.push_back(dir.to_vec());
                self.dirs.get_mut(dir).expect("inserted above").stream = Some(stream);
            }
            let listing = self.dirs.get_mut(dir).expect("inserted above");
            while let Some(stream) = listing.stream.as_mut() {
                match stream.next() {
                    Some(Ok(name)) => {
                        if listing.names.insert(name) {
                            self.held += 1;
                        }
                        if until(&listing.names) {
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        listing.stream = None;
                        return Err(error);
                    }
                    None => {
                        listing.complete = true;
                        listing.stream = None;
                        break;
                    }
                }
            }
            if listing.complete {
                self.open.retain(|open| open.as_slice() != dir);
            }
        }
        Ok(&self.dirs.get(dir).expect("inserted above").names)
    }
}

/// Where the resolver looks: beneath the root it holds, by descriptor
/// (Unix), or by path (elsewhere).
#[cfg(unix)]
type Disk = HeldDisk;
#[cfg(not(unix))]
type Disk = PathDisk;

/// The disk beneath a held root, by descriptor: each directory reached a
/// name at a time from the root, opened to be searched and never through a
/// link (`held::search_in`, `O_NOFOLLOW`), each name looked at in its
/// directory, itself (`fstatat`, `AT_SYMLINK_NOFOLLOW`).
#[cfg(unix)]
struct HeldDisk {
    root: crate::rooted::SourceRoot,
    /// The directories from the root down to the one last looked in, by
    /// their stored names, held — at most [`crate::enumeration::WALK_HOLDS`].
    chain: Vec<(Vec<u8>, std::os::unix::io::OwnedFd)>,
    /// One deeper than those, held for the look that reached it.
    deeper: Option<(Vec<Vec<u8>>, std::os::unix::io::OwnedFd)>,
    listings: Listings<HeldNames>,
}

/// A held directory's listing, name by name.
#[cfg(unix)]
struct HeldNames(crate::held::Directory);

#[cfg(unix)]
impl Iterator for HeldNames {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        use std::os::unix::ffi::OsStrExt as _;
        self.0
            .next_entry()
            .map(|listed| listed.map(|listed| listed.name().as_bytes().to_vec()))
    }
}

#[cfg(unix)]
impl HeldDisk {
    /// The disk beneath `root`, a folder held ([`Source::of`]).
    fn of(root: crate::rooted::SourceRoot) -> Self {
        Self {
            root,
            chain: Vec::new(),
            deeper: None,
            listings: Listings::default(),
        }
    }

    /// The directory `parent` (stored names from the root), held, as a
    /// descriptor valid until the next call.
    fn directory(&mut self, parent: &[Vec<u8>]) -> Result<std::os::unix::io::RawFd, LookFailed> {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::AsRawFd as _;
        let root = self.root.held_directory().map_err(LookFailed::Other)?;
        let shared = self
            .chain
            .iter()
            .zip(parent)
            .take_while(|((held, _), name)| held == *name)
            .count();
        self.chain.truncate(shared);
        if let Some((names, fd)) = &self.deeper {
            if names.as_slice() == parent {
                return Ok(fd.as_raw_fd());
            }
        }
        self.deeper = None;
        let mut below: Option<std::os::unix::io::OwnedFd> = None;
        for name in &parent[shared..] {
            let at = below
                .as_ref()
                .or(self.chain.last().map(|(_, held)| held))
                .map_or(root, |fd| fd.as_raw_fd());
            let reached = crate::held::search_in(at, std::ffi::OsStr::from_bytes(name))
                .map_err(|error| on_the_way(at, name, error))?;
            if below.is_none() && self.chain.len() < crate::enumeration::WALK_HOLDS {
                self.chain.push((name.clone(), reached));
            } else {
                below = Some(reached);
            }
        }
        if let Some(fd) = below {
            let raw = fd.as_raw_fd();
            self.deeper = Some((parent.to_vec(), fd));
            return Ok(raw);
        }
        Ok(self.chain.last().map_or(root, |(_, held)| held.as_raw_fd()))
    }

    fn look(&mut self, parent: &[Vec<u8>], name: &[u8]) -> Result<Looked, LookFailed> {
        use std::os::unix::ffi::OsStrExt as _;
        let at = self.directory(parent)?;
        let found =
            crate::held::stat_in(at, std::ffi::OsStr::from_bytes(name)).map_err(LookFailed::of)?;
        Ok(looked_of_stat(&found))
    }

    fn lists(&mut self, parent: &[Vec<u8>], name: &[u8]) -> io::Result<bool> {
        let names = self.listing(parent, |names| names.contains(name))?;
        Ok(names.contains(name))
    }

    fn names(&mut self, parent: &[Vec<u8>]) -> io::Result<Vec<Vec<u8>>> {
        Ok(self.listing(parent, |_| false)?.iter().cloned().collect())
    }

    fn listing(
        &mut self,
        parent: &[Vec<u8>],
        until: impl FnMut(&HashSet<Vec<u8>>) -> bool,
    ) -> io::Result<&HashSet<Vec<u8>>> {
        let at = self.directory(parent).map_err(|failed| match failed {
            LookFailed::Other(error) => error,
            LookFailed::Missing => io::Error::from(io::ErrorKind::NotFound),
            LookFailed::ThroughALink => io::Error::other(crate::rooted::ThroughALink {
                relative: parent
                    .iter()
                    .map(|name| Name::from_bytes(name.clone()).to_path())
                    .collect(),
            }),
        })?;
        let path = self.root.path().to_path_buf();
        self.listings.read_on(
            parent,
            || crate::held::Directory::of_held_root(at, path).map(HeldNames),
            until,
        )
    }
}

/// A step on the way that could not be taken: a link there (the open
/// refuses to follow it), or nothing.
#[cfg(unix)]
fn on_the_way(at: std::os::unix::io::RawFd, name: &[u8], error: io::Error) -> LookFailed {
    use std::os::unix::ffi::OsStrExt as _;
    let a_link = matches!(
        error.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
    ) && crate::held::stat_in(at, std::ffi::OsStr::from_bytes(name))
        .is_ok_and(|found| looked_of_stat(&found).kind == Found::Link);
    if a_link {
        LookFailed::ThroughALink
    } else {
        LookFailed::of(error)
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
fn looked_of_stat(found: &crate::held::Stat) -> Looked {
    use crate::listing::Kind;
    let mode = found.st_mode as u32;
    let kind = match mode & (libc::S_IFMT as u32) {
        kind if kind == libc::S_IFREG as u32 => Kind::File,
        kind if kind == libc::S_IFDIR as u32 => Kind::Directory,
        kind if kind == libc::S_IFLNK as u32 => Kind::Link,
        kind if kind == libc::S_IFIFO as u32 => Kind::Fifo,
        kind if kind == libc::S_IFSOCK as u32 => Kind::Socket,
        kind if kind == libc::S_IFCHR as u32 => Kind::CharDevice,
        kind if kind == libc::S_IFBLK as u32 => Kind::BlockDevice,
        _ => Kind::Other,
    };
    Looked {
        kind: found_of_kind(kind),
        identity: Some((found.st_dev as u64, found.st_ino as u64)),
        names: found.st_nlink as u64,
    }
}

/// The disk by path (off Unix, where a transfer's source is read by path
/// too): each name looked at itself (`symlink_metadata`), never followed.
#[cfg(not(unix))]
struct PathDisk {
    root: PathBuf,
    listings: Listings<std::vec::IntoIter<io::Result<Vec<u8>>>>,
}

#[cfg(not(unix))]
impl PathDisk {
    fn hold(source: &Path) -> io::Result<Self> {
        Ok(Self {
            root: source.to_path_buf(),
            listings: Listings::default(),
        })
    }

    fn path_of(&self, parent: &[Vec<u8>]) -> PathBuf {
        let mut path = self.root.clone();
        for name in parent {
            path.push(Name::from_bytes(name.clone()).to_path());
        }
        path
    }

    fn look(&mut self, parent: &[Vec<u8>], name: &[u8]) -> Result<Looked, LookFailed> {
        let path = self
            .path_of(parent)
            .join(Name::from_bytes(name.to_vec()).to_path());
        let found = std::fs::symlink_metadata(&path).map_err(LookFailed::of)?;
        let kind = found_of_kind(crate::listing::Kind::of(found.file_type()));
        let (identity, names) = match crate::transfers::filter::entry_identity(&path) {
            Some((identity, names)) => (Some(identity), names),
            None => (None, 1),
        };
        Ok(Looked {
            kind,
            identity,
            names,
        })
    }

    fn lists(&mut self, parent: &[Vec<u8>], name: &[u8]) -> io::Result<bool> {
        let path = self.path_of(parent);
        let names =
            self.listings
                .read_on(parent, || read_names(&path), |names| names.contains(name))?;
        Ok(names.contains(name))
    }

    fn names(&mut self, parent: &[Vec<u8>]) -> io::Result<Vec<Vec<u8>>> {
        let path = self.path_of(parent);
        Ok(self
            .listings
            .read_on(parent, || read_names(&path), |_| false)?
            .iter()
            .cloned()
            .collect())
    }
}

#[cfg(not(unix))]
fn read_names(path: &Path) -> io::Result<std::vec::IntoIter<io::Result<Vec<u8>>>> {
    Ok(std::fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name().as_encoded_bytes().to_vec()))
        .collect::<Vec<_>>()
        .into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_in(src: &Path, list: &str, destination: Option<&Path>) -> Resolution {
        resolve(&ResolveRequest {
            list: list.as_bytes(),
            list_name: "list.txt",
            source: src,
            destination_within: destination,
        })
        .expect("resolved")
    }

    fn entries(resolution: &Resolution) -> Vec<(String, Was)> {
        resolution
            .entries
            .iter()
            .map(|entry| (entry.shown(), entry.was))
            .collect()
    }

    fn skipped(resolution: &Resolution) -> Vec<(u64, SkipReason)> {
        resolution
            .report
            .skipped_lines
            .iter()
            .map(|skipped| (skipped.line, skipped.reason))
            .collect()
    }

    fn tree() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("photos/trip")).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("a.txt "), b"a space").unwrap();
        std::fs::write(src.join("photos/p1.jpg"), b"p").unwrap();
        std::fs::write(src.join("photos/trip/p2.jpg"), b"q").unwrap();
        std::fs::write(tmp.path().join("outside.txt"), b"o").unwrap();
        tmp
    }

    #[test]
    fn every_line_is_accounted_for_and_each_entry_is_what_it_names() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let list = "# a comment\na.txt \n\nphotos\nphotos/p1.jpg\na.txt\na.txt\nnope.txt\n../outside.txt\n";
        let resolved = resolve_in(&src, list, None);
        assert_eq!(
            entries(&resolved),
            vec![
                ("a.txt ".to_string(), Was::File),
                ("photos".to_string(), Was::Folder),
                ("a.txt".to_string(), Was::File),
            ]
        );
        assert_eq!(
            resolved
                .entries
                .iter()
                .map(|e| (e.number, e.line))
                .collect::<Vec<_>>(),
            vec![(1, 2), (2, 4), (3, 6)]
        );
        let report = &resolved.report;
        assert_eq!(
            (
                report.lines,
                report.comments,
                report.empty,
                report.duplicates,
                report.covered,
                report.skipped
            ),
            (9, 1, 1, 1, 1, 2)
        );
        assert_eq!(report.duplicate_lines, vec![7]);
        assert_eq!(report.covered_lines, vec![5]);
        assert_eq!(
            skipped(&resolved),
            vec![(8, SkipReason::NamesNothing), (9, SkipReason::ClimbsAbove)]
        );
        // Every line is one of them.
        assert_eq!(
            report.lines,
            report.comments
                + report.empty
                + report.duplicates
                + report.covered
                + report.skipped
                + resolved.entries.len() as u64
        );
    }

    #[test]
    fn the_root_is_an_entry_with_no_names_and_covers_every_other_line() {
        let tmp = tree();
        let src = tmp.path().join("src");
        // `find .`'s list.
        let list = ".\n./a.txt\n./photos\n./photos/trip/p2.jpg\n";
        let resolved = resolve_in(&src, list, None);
        assert_eq!(entries(&resolved), vec![(".".to_string(), Was::Folder)]);
        assert!(resolved.entries[0].is_root());
        assert_eq!(resolved.report.covered, 3);
        // An empty list holds no entry, and is told from the root.
        let none = resolve_in(&src, "", None);
        assert!(none.entries.is_empty());
    }

    #[test]
    fn a_full_path_inside_the_source_is_an_entry_and_one_outside_is_skipped() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let canonical = std::fs::canonicalize(&src).unwrap();
        let list = format!(
            "{}\n{}/a.txt\n{}/photos/trip\n{}\n{}/../outside.txt\n",
            canonical.display(),
            canonical.display(),
            src.display(),
            tmp.path().join("outside.txt").display(),
            canonical.display(),
        );
        let resolved = resolve_in(&src, &list, None);
        assert_eq!(entries(&resolved), vec![(".".to_string(), Was::Folder)]);
        assert_eq!(resolved.report.covered, 2);
        assert_eq!(
            skipped(&resolved),
            vec![
                (4, SkipReason::OutsideTheSource),
                (5, SkipReason::ClimbsAbove)
            ]
        );
    }

    #[test]
    fn a_line_inside_the_destination_is_skipped() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("out")).unwrap();
        std::fs::write(src.join("out/a"), b"x").unwrap();
        let resolved = resolve_in(&src, "out/a\nout\na.txt\n", Some(Path::new("out")));
        assert_eq!(entries(&resolved), vec![("a.txt".to_string(), Was::File)]);
        assert_eq!(
            skipped(&resolved),
            vec![
                (1, SkipReason::InsideTheDestination),
                (2, SkipReason::InsideTheDestination)
            ]
        );
    }

    #[test]
    fn a_source_that_is_one_file_is_the_root_by_its_own_name_and_nothing_else_is() {
        let tmp = tree();
        let file = tmp.path().join("src/a.txt");
        let list = format!("a.txt\n.\n{}\nother.txt\n../a.txt\n", file.display());
        let resolved = resolve_in(&file, &list, None);
        assert_eq!(entries(&resolved), vec![(".".to_string(), Was::File)]);
        assert_eq!(resolved.report.duplicates, 2);
        assert_eq!(resolved.report.source_is_one, Some(Was::File));
        assert_eq!(
            skipped(&resolved),
            vec![(4, SkipReason::NamesNothing), (5, SkipReason::ClimbsAbove)]
        );
    }

    /// TREE_FIDELITY D3 (`tf-5e`): a source typed `link`, nothing after its
    /// name, is the link itself — one entry and no folder, as a transfer
    /// holds it: the line naming it (its name, `.`, its full path, by any
    /// spelling of the folder that holds it) is the root, a link; any other
    /// line is skipped, and the full path of what it points to is outside
    /// it. Typed `link/`, the source is what it points to.
    #[cfg(unix)]
    #[test]
    fn a_source_typed_as_a_link_is_the_link_itself_and_only_the_line_naming_it_is_an_entry() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("src", &link).unwrap();
        std::os::unix::fs::symlink(".", tmp.path().join("alias")).unwrap();
        let target = std::fs::canonicalize(&src).unwrap();
        let list = format!(
            "link\n.\n{}\na.txt\n{}\n{}\n",
            link.display(),
            target.display(),
            tmp.path().join("alias/link").display(),
        );
        let resolved = resolve_in(&link, &list, None);
        assert_eq!(entries(&resolved), vec![(".".to_string(), Was::Link)]);
        assert_eq!(resolved.report.source_is_one, Some(Was::Link));
        assert_eq!(resolved.report.duplicates, 3, "{:?}", resolved.report);
        assert_eq!(
            skipped(&resolved),
            vec![
                (4, SkipReason::NamesNothing),
                (5, SkipReason::OutsideTheSource)
            ]
        );
        // Typed through it: what it points to, a folder.
        let through = resolve_in(Path::new(&format!("{}/", link.display())), "a.txt\n", None);
        assert_eq!(entries(&through), vec![("a.txt".to_string(), Was::File)]);
        assert_eq!(through.report.source_is_one, None);
        // A link to a file, and one to nothing, are links too.
        std::os::unix::fs::symlink("src/a.txt", tmp.path().join("flink")).unwrap();
        std::os::unix::fs::symlink("nowhere", tmp.path().join("dangling")).unwrap();
        for name in ["flink", "dangling"] {
            let resolved = resolve_in(&tmp.path().join(name), ".\n", None);
            assert_eq!(
                entries(&resolved),
                vec![(".".to_string(), Was::Link)],
                "{name}"
            );
        }
    }

    #[test]
    fn a_list_that_is_not_text_resolves_nothing() {
        let tmp = tree();
        let refused = resolve(&ResolveRequest {
            list: b"a.txt\n\xFF\n",
            list_name: "list.txt",
            source: &tmp.path().join("src"),
            destination_within: None,
        })
        .expect_err("refused");
        assert!(matches!(refused, ResolveError::List(_)));
    }

    #[test]
    fn the_report_keeps_a_bounded_number_of_skipped_lines_and_counts_the_rest() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let list: String = (0..KEPT + 5).map(|n| format!("missing-{n}\n")).collect();
        let resolved = resolve_in(&src, &list, None);
        assert_eq!(resolved.report.skipped, KEPT as u64 + 5);
        assert_eq!(resolved.report.skipped_lines.len(), KEPT);
        assert_eq!(resolved.report.skipped_cut(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_an_entry_of_its_own_and_a_path_through_one_is_skipped() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::os::unix::fs::symlink("photos", src.join("to-photos")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), src.join("out-link")).unwrap();
        let resolved = resolve_in(
            &src,
            "to-photos\nto-photos/p1.jpg\nout-link/outside.txt\nto-photos/\n",
            None,
        );
        assert_eq!(
            entries(&resolved),
            vec![("to-photos".to_string(), Was::Link)]
        );
        assert_eq!(
            skipped(&resolved),
            vec![
                (2, SkipReason::ThroughALink),
                (3, SkipReason::ThroughALink),
                (4, SkipReason::ThroughALink)
            ]
        );
    }

    /// A full path that reaches inside the source through a link OUTSIDE it
    /// does not lie inside the source: it is skipped, and nothing beneath
    /// the link is looked at.
    #[cfg(unix)]
    #[test]
    fn a_full_path_through_a_link_outside_the_source_lies_outside_it() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::os::unix::fs::symlink(src.join("photos"), tmp.path().join("alias")).unwrap();
        let list = format!(
            "{}\n{}\n",
            tmp.path().join("alias/p1.jpg").display(),
            tmp.path().join("alias").display()
        );
        let resolved = resolve_in(&src, &list, None);
        assert!(resolved.entries.is_empty());
        assert_eq!(
            skipped(&resolved),
            vec![
                (1, SkipReason::OutsideTheSource),
                (2, SkipReason::OutsideTheSource)
            ]
        );
        // The source's own path reached through a link above it is the
        // source.
        std::os::unix::fs::symlink(&src, tmp.path().join("src-alias")).unwrap();
        let list = format!("{}\n", tmp.path().join("src-alias/a.txt").display());
        let resolved = resolve_in(&src, &list, None);
        assert_eq!(entries(&resolved), vec![("a.txt".to_string(), Was::File)]);
    }

    /// Under `scripts/linux/fold-run.sh`: a spelling the folder does not
    /// list, which the disk finds as a file of two names, cannot be told to
    /// be one directory entry. Elsewhere said, and passed.
    #[cfg(unix)]
    #[test]
    fn a_folded_spelling_of_a_file_of_two_names_is_not_one_entry() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::fs::write(src.join("x.txt"), b"x").unwrap();
        std::fs::hard_link(src.join("x.txt"), src.join("y.txt")).unwrap();
        if !src.join("X.TXT").exists() {
            eprintln!(
                "a_folded_spelling_of_a_file_of_two_names_is_not_one_entry: this filesystem \
                 keeps case; the folding case was NOT run here"
            );
            return;
        }
        let resolved = resolve_in(&src, "X.TXT\n", None);
        assert!(resolved.entries.is_empty());
        assert_eq!(skipped(&resolved), vec![(1, SkipReason::NotOneEntry)]);
    }

    #[cfg(unix)]
    #[test]
    fn what_no_transfer_carries_is_skipped_by_its_kind() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let fifo = std::ffi::CString::new(src.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path, outliving the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let resolved = resolve_in(&src, "pipe\na.txt/\nphotos/p1.jpg/x\n", None);
        assert!(resolved.entries.is_empty());
        assert_eq!(
            skipped(&resolved),
            vec![
                (1, SkipReason::NotCarried(NotCarriedKind::Fifo)),
                (2, SkipReason::NamesNothing),
                (3, SkipReason::NamesNothing)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn two_hard_linked_names_are_two_entries() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::fs::hard_link(src.join("a.txt"), src.join("b.txt")).unwrap();
        let resolved = resolve_in(&src, "a.txt\nb.txt\n", None);
        assert_eq!(
            entries(&resolved),
            vec![
                ("a.txt".to_string(), Was::File),
                ("b.txt".to_string(), Was::File)
            ]
        );
    }

    #[test]
    fn a_step_up_inside_the_source_is_taken_by_the_disk_and_a_name_keeps_its_bytes() {
        let tmp = tree();
        let src = tmp.path().join("src");
        let resolved = resolve_in(&src, "photos/trip/../../photos\n", None);
        assert_eq!(
            entries(&resolved),
            vec![("photos".to_string(), Was::Folder)]
        );
        let resolved = resolve_in(&src, "photos/..\n", None);
        assert_eq!(entries(&resolved), vec![(".".to_string(), Was::Folder)]);
        assert_eq!(
            Name::from_bytes(b"d\xFF".to_vec()),
            Name::Bytes(b"d\xFF".to_vec())
        );
        assert_eq!(Name::from_bytes(b"d".to_vec()), Name::Text("d".into()));
    }

    /// Under `scripts/linux/fold-run.sh` (a filesystem that folds case):
    /// `REPORT` and `Report` are one entry, saved under the name the folder
    /// stores. Elsewhere said, and passed.
    #[test]
    fn two_spellings_of_one_name_where_the_source_folds_case_are_one_entry() {
        let tmp = tree();
        let src = tmp.path().join("src");
        std::fs::write(src.join("Report.txt"), b"r").unwrap();
        if !src.join("REPORT.TXT").exists() {
            eprintln!(
                "two_spellings_of_one_name_where_the_source_folds_case_are_one_entry: this \
                 filesystem keeps case; the folding case was NOT run here"
            );
            let resolved = resolve_in(&src, "Report.txt\nREPORT.TXT\n", None);
            assert_eq!(
                entries(&resolved),
                vec![("Report.txt".to_string(), Was::File)]
            );
            assert_eq!(skipped(&resolved), vec![(2, SkipReason::NamesNothing)]);
            return;
        }
        let resolved = resolve_in(&src, "REPORT.TXT\nReport.txt\nPHOTOS\n", None);
        assert_eq!(
            entries(&resolved),
            vec![
                ("Report.txt".to_string(), Was::File),
                ("photos".to_string(), Was::Folder)
            ]
        );
        assert_eq!(resolved.report.duplicates, 1);
    }
}
